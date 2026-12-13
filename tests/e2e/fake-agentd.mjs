// Fake agentd for end-to-end tests: no model. Messages drive it:
//   EDIT <file> <line> <secs> <text...>   sleep, then set that line (1-based) of /work/<file>
//   a resolve prompt ("[TeX dojo] ...")   resolve every clash in /work, keeping main's side
import fs from 'node:fs';
import readline from 'node:readline';
const write = (o) => process.stdout.write(JSON.stringify(o) + '\n');
const event = (e, x = {}) => write({ agentd: { event: e, ...x } });
const queue = [];
let busy = false;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function resolveAll(dir) {
  for (const f of fs.readdirSync(dir)) {
    const p = `${dir}/${f}`;
    if (!fs.statSync(p).isFile() || !f.endsWith('.tex')) continue;
    const lines = fs.readFileSync(p, 'utf8').split('\n');
    const out = [];
    let mode = null;
    for (const l of lines) {
      if (l.startsWith('<<<<<<< ')) mode = 'ours';
      else if (l.startsWith('||||||| ')) mode = 'base';
      else if (l === '=======') mode = 'theirs';
      else if (l.startsWith('>>>>>>> ')) mode = null;
      else if (mode === null || mode === 'theirs') out.push(l);
    }
    fs.writeFileSync(p, out.join('\n'));
  }
}
async function turn(text) {
  write({ sdk: { type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: `fake: ${text.slice(0, 80)}` }] } } });
  if (text.startsWith('JSON ')) {
    const j = JSON.parse(text.slice(5));
    write({ sdk: { type: 'assistant', message: { role: 'assistant', content: [{ type: 'tool_use', id: 'tu1', name: 'Edit', input: { file_path: `/work/${j.file}` } }] } } });
    await sleep((j.sleep ?? 0) * 1000);
    const p = `/work/${j.file}`;
    const lines = fs.readFileSync(p, 'utf8').split('\n');
    for (const [n, t] of j.edits) lines[n - 1] = t;
    fs.writeFileSync(p, lines.join('\n'));
    write({ sdk: { type: 'result', subtype: 'success', is_error: false } });
    return;
  }
  const m = /^EDIT (\S+) (\d+) (\d+) (.*)$/s.exec(text.trim());
  if (m) {
    await sleep(Number(m[3]) * 1000);
    const p = `/work/${m[1]}`;
    const lines = fs.readFileSync(p, 'utf8').split('\n');
    lines[Number(m[2]) - 1] = m[4];
    fs.writeFileSync(p, lines.join('\n'));
  } else if (text.startsWith('[TeX dojo]') && text.includes('conflict markers')) {
    if (process.env.FAKE_LEAVE_MARKERS) {} else resolveAll('/work');
  }
  write({ sdk: { type: 'result', subtype: 'success', is_error: false } });
}
async function pump() {
  if (busy) return;
  busy = true;
  while (queue.length) {
    const t = queue.shift();
    await turn(t);
    event('turn_end', { subtype: 'success', interrupted: false, idle: queue.length === 0 });
  }
  busy = false;
  await sleep(3000); // a slow wind-down: the editor's stop arrives first
  // like agentd: Claude finished and nothing waits, so the run is over
  event('exit', { reason: 'done' });
  process.exit(0);
}
event('ready');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (l) => {
  const msg = JSON.parse(l);
  if (msg.type === 'user') { event('accepted'); queue.push(msg.text); pump(); }
  else if (msg.type === 'stop') { event('exit', { reason: 'stopped' }); process.exit(0); }
});
rl.on('close', () => { event('exit', { reason: 'closed' }); process.exit(0); });
