// Fixture for same-site-links-live.mjs: a page of target=_blank links, with
// each document request logged to <log> (one JSON line each).
//   node links-server.mjs <port> <log>
import http from 'node:http';
import fs from 'node:fs';

const [, , port, log] = process.argv;
const at = (host, path) => `http://${host}:${port}${path}`;
const links = [
  ['same', at('www.example.com', '/same')],
  ['sub', at('shop.example.com', '/sub')],
  ['cross', at('www.example.org', '/cross')],
  ['bounce', at('www.example.org', '/bounce')],
];
http.createServer((q, r) => {
  if (!q.url.includes('favicon')) {
    fs.appendFileSync(log, JSON.stringify({
      host: q.headers.host.split(':')[0], path: q.url, cookie: q.headers.cookie || '', referer: q.headers.referer || '',
      site: q.headers['sec-fetch-site'] || '-', user: q.headers['sec-fetch-user'] || '-',
    }) + '\n');
  }
  if (q.url === '/bounce') { r.writeHead(302, { location: at('www.example.com', '/back') }); return r.end(); }
  const domain = q.headers.host.replace(/^[^.]+\.|:.*$/g, '');
  r.writeHead(200, {
    'content-type': 'text/html',
    'set-cookie': ['strict=1; SameSite=Strict; Path=/; Domain=' + domain, 'lax=1; SameSite=Lax; Path=/; Domain=' + domain],
  });
  r.end('<!doctype html><title>' + q.url + '</title>' + (q.url.startsWith('/page')
    ? links.map(([id, href]) => `<p><a id="${id}" target="_blank" href="${href}">${id}</a>`).join('') : '<p>ok'));
}).listen(Number(port), '127.0.0.1');
