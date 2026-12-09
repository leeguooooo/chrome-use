// Header-logging fixture for open-direct-live.mjs: logs each document
// request's fetch metadata to <log> (one JSON line each).
//   node headers-server.mjs <port> <log>
import http from 'node:http';
import fs from 'node:fs';

const [, , port, log] = process.argv;
const spa = `<script>
navigation.addEventListener('navigate', e => {
  if (new URL(e.destination.url).pathname.startsWith('/spa/')) e.intercept({ handler() { document.title = 'routed ' + location.pathname; } });
});
</script>`;
http.createServer((q, r) => {
  if (!q.url.includes('favicon')) {
    fs.appendFileSync(log, JSON.stringify({
      host: q.headers.host,
      path: q.url,
      site: q.headers['sec-fetch-site'] || '-',
      user: q.headers['sec-fetch-user'] || '-',
      referer: q.headers.referer ? 'ref' : 'noref',
      custom: q.headers['x-od'] || null,
    }) + '\n');
  }
  r.setHeader('content-type', 'text/html');
  r.end('<!doctype html><title>od ' + q.url + '</title><p>ok</p>' + (q.url.startsWith('/spa') ? spa : ''));
}).listen(Number(port), '127.0.0.1');
