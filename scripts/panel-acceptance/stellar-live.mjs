// Isolated macOS Chrome for Testing benchmark. Supply a staged HOST_BIN,
// CHROME and unpacked EXT_DIR as for queue-live.mjs. No real profile.
// MainPct is renderer main-thread task time. ChromePct sums process CPU time
// for surviving test browser PIDs, where one fully occupied core is 100%.
// Footprint is sampled from proc_pid_rusage, not the JS heap size.
import fs from 'node:fs';
import {spawnSync} from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { startRig, cleanup, openTab } from './rig.mjs';
import { waitFor, sleep } from './lib.mjs';

const dir = path.dirname(fileURLToPath(import.meta.url));
const work = process.env.WORK || fs.mkdtempSync('/tmp/stellar-');
const out = process.env.OUT || path.join(work, 'out');
fs.mkdirSync(out, { recursive: true });
const evidence = { work, hostBin: process.env.HOST_BIN, steps: [], exceptions: [] };
const step = (name, data = {}) => { evidence.steps.push({ name, at: new Date().toISOString(), ...data }); console.log(`[stellar] ${name}`, JSON.stringify(data).slice(0, 800)); };
const failures = [];
const check = (ok, message) => { console.log(`[stellar] ${ok ? 'PASS' : 'FAIL'} ${message}`); if (!ok) failures.push(message); };


const rig = await startRig({ dir, work, hostBin: process.env.HOST_BIN, chrome: process.env.CHROME, extDir: process.env.EXT_DIR, sitePort: 8951, cdpPort: 9412 });
evidence.chrome = rig.chromeVersion; evidence.extension = rig.extensionVersion;
const A = rig.cdp, b = rig.browser;
const shot = async (sid, name) => { const s = await b.send('Page.captureScreenshot', { format: 'png' }, sid); fs.writeFileSync(path.join(out, `${name}.png`), Buffer.from(s.data, 'base64')); };
try {
  // The panel of one tab, opened the way the toolbar button does: a trusted
  // click in a window of its own.
  const tab = await openTab(rig, rig.site + '/a');
  const win = await rig.ev(`chrome.windows.create({ url: chrome.runtime.getURL('popup.html'), focused: true })`);
  const opener = await waitFor(async () => (await b.send('Target.getTargets')).targetInfos.find(t => t.url.endsWith('/popup.html') && t.type === 'page'), { label: 'opener page' });
  const osid = await A.attach(opener.targetId);
  await waitFor(() => A.evaluate(osid, 'document.readyState === "complete"'), { label: 'opener load' });
  await A.evaluate(osid, `(() => { const b = document.createElement('button'); b.style = 'position:fixed;left:0;top:0;width:200px;height:80px;z-index:2147483647'; b.onclick = () => { chrome.sidePanel.setOptions({ tabId: ${tab.tabId}, path: 'sidepanel.html?tab=${tab.tabId}', enabled: true }); chrome.sidePanel.open({ tabId: ${tab.tabId} }); }; document.body.append(b); return true; })()`);
  await A.click(osid, 50, 40);
  const target = await waitFor(async () => (await b.send('Target.getTargets')).targetInfos.find(t => t.url.endsWith(`/sidepanel.html?tab=${tab.tabId}`)), { timeout: 15000, label: 'side panel' });
  await rig.ev(`chrome.windows.remove(${win.id})`);
  const sid = await A.attach(target.targetId);
  b.listeners.push(m => { if (m.sessionId === sid && m.method === 'Runtime.exceptionThrown') evidence.exceptions.push(m.params.exceptionDetails?.exception?.description || m.params.exceptionDetails?.text); });
  await b.send('Runtime.enable', {}, sid);
  await b.send('Page.enable', {}, sid);
  await b.send('Emulation.setDeviceMetricsOverride', { width: 420, height: 900, deviceScaleFactor: 1, mobile: false }, sid).catch(() => {});
  const run = expression => A.evaluate(sid, expression);
  await waitFor(() => run(`document.readyState === 'complete' && document.getElementById('connection').classList.contains('ok')`), { timeout: 30000, label: 'panel connected' });
  await sleep(2000);

  const capture = async (name,w,h,dark) => {
    await b.send('Emulation.setDeviceMetricsOverride', { width:w,height:h,deviceScaleFactor:1,mobile:false },sid);
    await b.send('Emulation.setEmulatedMedia',{features:[{name:'prefers-color-scheme',value:dark?'dark':'light'}]},sid);
    await sleep(280);await shot(sid,name);
    step(name,await run('({width:innerWidth,overflow:document.documentElement.scrollWidth>innerWidth,chatWidth:document.querySelector("main").scrollWidth,box:document.querySelector(".input-box").getBoundingClientRect().height})'));
  };
  await run('document.getElementById("workIn").value="window";document.getElementById("workIn").dispatchEvent(new Event("change"));true');
  await sleep(350);
  await capture('empty',360,740,false);
  await b.send('Performance.enable',{},sid)
  const info=()=>run(`(()=>({theme:document.querySelector('#panelTheme').value,anim:document.querySelector('#stellarStage').getAnimations({subtree:true}).map(a=>a.animationName),assets:[getComputedStyle(document.querySelector('#stellarStage'),'::before'), getComputedStyle(document.querySelector('.stellar-sphere')),getComputedStyle(document.querySelector('.stellar-film'))].map(x=>x.backgroundImage.split('/').at(-1).split(String.fromCharCode(34))[0]),hidden:document.hidden,overflow:document.documentElement.scrollWidth>innerWidth}))()`)
  const setTheme=async value=>{
    await run(`(()=>{const p=document.getElementById("panelTheme");p.value=${JSON.stringify(value)};p.dispatchEvent(new Event('change'));return true})()`)
    await sleep(240)
  }
  const usage=async()=>{
    const processes=(await b.send('SystemInfo.getProcessInfo')).processInfo;
    const footprint=JSON.parse(spawnSync('/usr/bin/python3',['-c',`import ctypes as c,json,sys
lib=c.CDLL('/usr/lib/libproc.dylib')
d={}
for pid in sys.argv[1:]:
 x=(c.c_uint64*32)()
 if lib.proc_pid_rusage(int(pid),0,c.byref(x))==0:d[pid]=round(x[9]/1048576,3)
print(json.dumps(d))`,...processes.map(p=>String(p.id))],{encoding:'utf8'}).stdout)
    const metrics=Object.fromEntries((await b.send('Performance.getMetrics',{},sid)).metrics.map(v=>[v.name,v.value]))
    return {time:metrics.Timestamp,cpu:Object.fromEntries(processes.map(p=>[p.id,p.cpuTime])),
      main:metrics.TaskDuration,heap:metrics.JSHeapUsedSize/1048576,dom:metrics.Nodes,listeners:metrics.JSEventListeners,
      footprint,renderers:processes.filter(p=>p.type.toLowerCase()==='renderer').map(p=>p.id)}
  }
  async function measure(name,ms){
    const a=await usage(),meta=await info()
    await sleep(ms)
    const z=await usage(),seconds=z.time-a.time,keys=Object.keys(z.cpu).filter(k=>k in a.cpu)
    const sum=(d,ids=Object.keys(d))=>ids.reduce((n,id)=>n+(d[id]||0),0)
    const round=x=>Number(x.toFixed(3))
    step(name,{...meta,seconds:round(seconds),processes:keys.length,mainPct:round((z.main-a.main)*100/seconds),
      chromePct:round((sum(z.cpu,keys)-sum(a.cpu,keys))*100/seconds),
      rendererMiB:round(sum(z.footprint,z.renderers)),browserMiB:round(sum(z.footprint)),heapMiB:round(z.heap),dom:z.dom,listeners:z.listeners})
  }
  check(await run('document.getElementById("stellarStage").hidden && !document.querySelector("main").classList.contains("stellar")'),'default hides theme')
  check((await info()).assets.every(asset=>asset==='none'),'disabled theme has no artwork URLs')
  // Let the temporary opener processes exit before comparing footprints.
  await sleep(24000)
  await measure('system',10000)
  await setTheme('still')
  check((await info()).anim.length===0 && !(await info()).assets.includes('stellar-spin.webp'),'still skips animation strip')
  await measure('still',10000)
  await capture('stellar',360,740,false)
  await setTheme('motion')
  check((await info()).anim.includes('stellar-spin'),'active motion')
  await measure('motion',10000)
  await sleep(3400)
  check((await info()).anim.length===0,'motion settled')
  await measure('settled',10000)
  await b.send('Emulation.setEmulatedMedia',{features:[{name:'prefers-reduced-motion',value:'reduce'}]},sid)
  await setTheme('default');await setTheme('motion')
  check((await info()).anim.length===0,'reduced motion has no animation')
  await b.send('Emulation.setEmulatedMedia',{features:[]},sid)
  await setTheme('still');await setTheme('motion');
  await run('document.getElementById("agentsTab").click();true');await sleep(500)
  check((await info()).anim.length===0,'settings page stops theme')
  await run('document.getElementById("chatTab").click();true')
  await setTheme('default')
  await b.send('HeapProfiler.collectGarbage',{},sid)
  const base=await usage()
  for (let i=0;i<30;i++) await run(`(()=>{const p=document.getElementById("panelTheme");for(const v of ['still','motion','default']){p.value=v;p.dispatchEvent(new Event('change'));void p.offsetWidth}return true})()`)
  await sleep(1600)
  await b.send('HeapProfiler.collectGarbage',{},sid)
  const end=await usage()
  step('toggle',{heapDeltaMiB:end.heap-base.heap,dom:end.dom-base.dom,listeners:end.listeners-base.listeners,animations:(await info()).anim.length})
  check(end.dom-base.dom<15&&end.listeners-base.listeners<6&&end.heap-base.heap<1&&(await info()).anim.length===0,'30 cycles bounded retained heap, nodes and listeners')
  await setTheme('motion')
  await run('document.getElementById("disableStellar").click();true')
  await waitFor(async()=> (await rig.ev("chrome.storage.local.get('ab_panel_theme')")).ab_panel_theme==='default',{label:'opt out saved'})
  check((await info()).theme==='default'&&(await info()).anim.length===0&&(await info()).assets.every(asset=>asset==='none'),'one click disables background and motion')
  await b.send('Page.reload',{},sid)
  await sleep(1700)
  await waitFor(()=>run('document.readyState==="complete" && document.querySelector("#connection").classList.contains("ok")'),{label:'reopen'})
  check((await info()).theme==='default' && await run('document.getElementById("stellarStage").hidden'),'off survives reload')
  await setTheme('motion')
  const page=await rig.ev("chrome.tabs.create({url:chrome.runtime.getURL('sidepanel.html?mode=tab'),active:true})")
  const pageTarget=await waitFor(async()=> (await b.send('Target.getTargets')).targetInfos.find(t=>t.url.endsWith('sidepanel.html?mode=tab')),{label:'tab panel'})
  const second=await A.attach(pageTarget.targetId)
  await waitFor(()=>A.evaluate(second,'document.getElementById("panelTheme")?.value==="motion"'),{label:'theme restored in new tab'})
  await rig.ev('chrome.tabs.update('+tab.tabId+',{active:true})')
  await sleep(600)
  const hidden=await A.evaluate(second,'({hidden:document.hidden,animations:document.getElementById("stellarStage").getAnimations({subtree:true}).length})')
  step('hidden',hidden)
  check(hidden.hidden && hidden.animations===0,'real background tab has no running theme animation')
  await rig.ev('chrome.tabs.remove('+page.id+')')
  await sleep(900)
  await setTheme('motion')
  await run('document.getElementById("chatMenu").open=true;true')
  await capture('theme-menu',360,720,true)
  await run('document.getElementById("chatMenu").open=false;true')

  check(evidence.exceptions.length===0,'no panel errors')
} catch (e) {
  failures.push(String(e.stack || e));
  console.log('[stellar] ERROR', e.stack || e);
} finally {
  evidence.failures = failures;
  fs.writeFileSync(path.join(out, 'evidence.json'), JSON.stringify(evidence, null, 1));
  await cleanup(rig);
  console.log(`[stellar] ${failures.length ? 'FAILED' : 'PASSED'}; evidence in ${out}`);
  process.exit(failures.length ? 1 : 0);
}
