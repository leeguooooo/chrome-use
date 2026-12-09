// Header-logging fixture for open-direct-live.mjs: logs each request's
// fetch metadata to <log> (one JSON line each).
//   node headers-server.mjs <port> <log>
// /slow*  answers after 6 s; any ?delay=<ms> holds the answer that long;
// /imgpage has an image that never loads; /redir 302s to localhost (another site);
// /probe* reports, while the document parses, what the page sees of
// automation (navigator.webdriver, visibility, focus) via /beacon;
// /spa/*  has a router that takes /spa/ navigations over.
import http from 'node:http';
import fs from 'node:fs';

const [, , port, log] = process.argv;
const spa = `<script>
navigation.addEventListener('navigate', e => {
  if (new URL(e.destination.url).pathname.startsWith('/spa/')) e.intercept({ handler() { document.title = 'routed ' + location.pathname; } });
});
</script>`;
// First beacon while parsing; the second 1.5 s later, with how many
// visibilitychange events fired and the visibility-state timeline.
const probe = `<script>
(() => {
  const page = location.pathname + location.search;
  const send = (k, extra) => { new Image().src = '/beacon?' + new URLSearchParams({ k, page, vis: document.visibilityState, focus: String(document.hasFocus()), ...extra }); };
  let changes = 0;
  document.addEventListener('visibilitychange', () => { changes++; });
  send('parse', { wd: String(navigator.webdriver), hist: String(history.length) });
  setTimeout(() => send('later', { changes: String(changes), entries: performance.getEntriesByType('visibility-state').map(e => e.name + '@' + Math.round(e.startTime)).join(',') }), 1500);
})();
</script>`;
http.createServer(async (q, r) => {
  const path = q.url;
  if (!path.includes('favicon')) {
    fs.appendFileSync(log, JSON.stringify({
      host: q.headers.host,
      path,
      site: q.headers['sec-fetch-site'] || '-',
      user: q.headers['sec-fetch-user'] || '-',
      referer: q.headers.referer ? 'ref' : 'noref',
      custom: q.headers['x-od'] || null,
    }) + '\n');
  }
  if (path.startsWith('/slow')) await new Promise(res => setTimeout(res, 6000));
  const delay = Number(new URL(path, 'http://x').searchParams.get('delay') || 0);
  if (delay) await new Promise(res => setTimeout(res, delay));
  if (path === '/redir') {
    r.writeHead(302, { location: 'http://localhost:' + port + '/landed' });
    return r.end();
  }
  r.setHeader('content-type', 'text/html');
  // A page whose image never finishes: the document commits, `load` never fires.
  if (path.startsWith('/imgpage')) return r.end('<!doctype html><title>img</title><p>text before the image</p><img src="/hangimg?delay=600000">');
  r.end('<!doctype html><title>od ' + path + '</title><p>ok</p>' + (path.startsWith('/spa') ? spa : '') + (path.startsWith('/probe') ? probe : ''));
}).listen(Number(port), '127.0.0.1');
