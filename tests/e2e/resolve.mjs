// End-to-end: autosave rolling, server-side merge, and a chat turn that clashes with the
// owner's edits. See README.md here. Needs a server on 127.0.0.1:8080 running fake-agentd.mjs.
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
const url = "http://127.0.0.1:8080", auth = { Authorization: "Bearer testtoken-0123456789abcdef" };
const j = async (path, init = {}) => {
  const r = await fetch(url + path, { ...init, headers: { ...auth, ...(init.body && typeof init.body === "string" ? { "Content-Type": "application/json" } : {}), ...(init.headers ?? {}) } });
  const t = await r.text();
  if (!r.ok) throw Object.assign(new Error(`${init.method ?? "GET"} ${path}: ${r.status} ${t}`), { status: r.status });
  return t ? JSON.parse(t) : null;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let fails = 0;
const check = (name, ok, extra = "") => { console.log(`${ok ? "ok  " : "FAIL"} ${name}${extra ? ": " + extra : ""}`); if (!ok) fails++; };
async function text(doc, rev = "main", file = "main.tex") {
  const r = await fetch(`${url}/documents/${doc}/archive?rev=${rev}`, { headers: auth });
  const d = mkdtempSync(join(tmpdir(), "td-"));
  writeFileSync(join(d, "a.tgz"), Buffer.from(await r.arrayBuffer()));
  return execFileSync("tar", ["xzOf", join(d, "a.tgz"), file]).toString();
}
async function save(doc, base, body, flags = {}) {
  const d = mkdtempSync(join(tmpdir(), "td-"));
  mkdirSync(join(d, ".texdojo"));
  writeFileSync(join(d, ".texdojo/sync.json"), JSON.stringify({ base, delete: [], ...flags }));
  writeFileSync(join(d, "main.tex"), body);
  execFileSync("tar", ["czf", join(d, "up.tgz"), "-C", d, ".texdojo/sync.json", "main.tex"]);
  return j(`/documents/${doc}/files`, { method: "PUT", headers: { "Content-Type": "application/gzip" }, body: readFileSync(join(d, "up.tgz")) });
}
const head = async (doc) => (await j(`/documents/${doc}`)).head;
const setLine = (t, n, s) => { const l = t.split("\n"); l[n - 1] = s; return l.join("\n"); };

const doc = (await j("/documents", { method: "POST", body: JSON.stringify({ title: "Clash test", slug: "clash" + Date.now() % 100000 }) })).slug;
{
  const body = ["\\documentclass{article}", "\\begin{document}", ...Array.from({ length: 30 }, (_, i) => `Line ${i + 3} of the text.`), "\\end{document}", ""].join("\n");
  await save(doc, await head(doc), body, {});
}
const orig = await text(doc);
const lines = orig.split("\n");
console.log(`doc ${doc}, ${lines.length} lines`);
// pick two body lines far apart
const L1 = 5;
const L2 = 25;
console.log("lines", L1, JSON.stringify(lines[L1 - 1]), L2, JSON.stringify(lines[L2 - 1]));

// --- autosave rolls
let h0 = await head(doc);
const v0 = (await j(`/documents/${doc}/versions`)).length;
let r1 = await save(doc, h0, orig + "\n% a1\n", { autosave: true, merge: true });
let r2 = await save(doc, r1.commit, orig + "\n% a1 a2\n", { autosave: true, merge: true });
const v2 = await j(`/documents/${doc}/versions`);
check("two autosaves make one commit", v2.length === v0 + 1 && r2.rolled && !r1.rolled, `${v0}->${v2.length}, rolled ${r1.rolled}/${r2.rolled}, msg ${JSON.stringify(v2[0].message)}`);
// stale save merges
let r3 = await save(doc, r1.commit, setLine(orig + "\n% a1\n", 1, lines[0] + " %stale"), { autosave: true, merge: true });
const t3 = await text(doc);
check("a stale save merges on the server", r3.merged && t3.includes("% a1 a2") && t3.includes("%stale"));
// back to the original text, sealed by a manual save
await save(doc, r3.commit, orig, {});
h0 = await head(doc);

// --- clash: a chat turn edits L1 and L2 over 6 s; meanwhile the owner changes L1
try { await j("/agent/credentials", { method: "PUT", body: JSON.stringify({ secret: "sk-ant-api03-" + "x".repeat(40), verify: false }) }); } catch (e) { console.log(e.message); }
const run = await j(`/documents/${doc}/agent/runs`, { method: "POST", body: JSON.stringify({ prompt: "JSON " + JSON.stringify({ file: "main.tex", sleep: 6, edits: [[L1, "CHAT L1"], [L2, "CHAT L2"]] }), session: "new", accept: "auto" }) });
console.log("run", run.id, run.status);
await sleep(2500);
await save(doc, h0, setLine(orig, L1, "OWNER L1"), { autosave: true, merge: true });
const ownerHead = await head(doc);
// wait for the first run to end and a resolve run to follow
let resolveRun = null;
for (let i = 0; i < 60 && !resolveRun; i++) {
  await sleep(1000);
  const ev = (await fetch(`${url}/agent/runs/${run.id}/events?after=0`, { headers: auth }).then((r) => r.text())).trim().split("\n").map((l) => JSON.parse(l));
  const st = ev.find((e) => e.type === "resolve" && e.status === "started");
  if (st) resolveRun = st.run;
  if (ev.some((e) => e.type === "done") && !st && i > 3) { console.log(ev.map((e) => e.type + ":" + (e.status ?? "")).join(" ")); break; }
}
check("a clash starts a resolve run", !!resolveRun, resolveRun ?? "");
let done = false;
for (let i = 0; i < 60 && resolveRun && !done; i++) {
  await sleep(1000);
  const r = await j(`/agent/runs/${resolveRun}`);
  done = !["queued", "starting", "running"].includes(r.status);
}
if (resolveRun) {
  const ev = (await fetch(`${url}/agent/runs/${resolveRun}/events?after=0`, { headers: auth }).then((r) => r.text())).trim().split("\n").map((l) => JSON.parse(l));
  console.log("resolve run events:", ev.map((e) => e.type + (e.status ? ":" + e.status : "")).join(" "));
}
const after = await text(doc);
check("main keeps the owner's L1 and Claude's L2, no markers", after.split("\n")[L1 - 1] === "OWNER L1" && after.split("\n")[L2 - 1] === "CHAT L2" && !after.includes("<<<<<<<"), JSON.stringify([after.split("\n")[L1 - 1], after.split("\n")[L2 - 1]]));
const turns = resolveRun ? await j(`/agent/runs/${resolveRun}/turns`) : [];
const rt = turns.find((t) => t.kind === "resolve");
check("the resolve turn is recorded, merged and unreviewed", rt && rt.status === "merged" && rt.reviewed === false && rt.resolves_main === ownerHead && rt.paths.includes("main.tex"), JSON.stringify(rt));
const v = await j(`/documents/${doc}/versions?limit=5`);
console.log("history:", v.map((x) => `${x.commit.slice(0, 7)} ${x.author} ${x.message.split("\n")[0]}`).join(" | "));
// undo
if (rt) {
  await j(`/agent/runs/${resolveRun}/turns/${rt.turn}/revert`, { method: "POST" });
  const u = await text(doc);
  check("undo resolution: the owner's text, without Claude's clashing turn", u === setLine(orig, L1, "OWNER L1"), JSON.stringify([u.split("\n")[L1 - 1], u.split("\n")[L2 - 1]]));
  const t2 = await j(`/agent/runs/${resolveRun}/turns`);
  const t1 = await j(`/agent/runs/${run.id}/turns`);
  check("turns marked reverted", t2.find((t) => t.kind === "resolve").status === "reverted" && t1.every((t) => t.status === "reverted"), JSON.stringify([t1.map((t) => t.status), t2.map((t) => t.status)]));
  await j(`/agent/runs/${resolveRun}/turns/${rt.turn}/reviewed`, { method: "POST" });
  check("reviewed flag", (await j(`/agent/runs/${resolveRun}/turns`)).find((t) => t.kind === "resolve").reviewed === true);
}
console.log(fails ? `${fails} FAILED` : "all passed");
process.exit(fails ? 1 : 0);
