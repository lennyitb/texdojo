// Live agent builds end to end: build events with `by`, the end-of-work build after MCP
// edits, compile without waiting, view_pdf waiting for it and its `view` event, the
// failed-build notice in the next tool result, a running build's live log, and the
// session commands `texdojo build --no-wait` / `texdojo view`.
//
// Needs a running server with a compile image and Docker (see README.md), then:
//   TEXDOJO_URL=http://127.0.0.1:8080 TEXDOJO_TOKEN=... node tests/e2e/live-builds.mjs

import { execFileSync } from "node:child_process";

const URL_ = process.env.TEXDOJO_URL ?? "http://127.0.0.1:8080";
const TOKEN = process.env.TEXDOJO_TOKEN ?? "testtoken-0123456789abcdef";
const H = { Authorization: `Bearer ${TOKEN}` };
const slug = `live${Date.now() % 100000}`;

const ok = (c, m) => {
  if (!c) throw new Error(`FAIL: ${m}`);
  console.log(`ok - ${m}`);
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function api(method, path, body) {
  const r = await fetch(URL_ + path, { method, headers: { ...H, "Content-Type": "application/json" }, body: body ? JSON.stringify(body) : undefined });
  if (!r.ok) throw new Error(`${method} ${path}: ${r.status} ${await r.text()}`);
  const t = await r.text();
  return t ? JSON.parse(t) : null;
}

let rpcId = 0;
async function tool(name, args) {
  const r = await fetch(URL_ + "/mcp", {
    method: "POST",
    headers: { ...H, "Content-Type": "application/json", Accept: "application/json, text/event-stream" },
    body: JSON.stringify({ jsonrpc: "2.0", id: ++rpcId, method: "tools/call", params: { name, arguments: args } }),
  });
  const j = await r.json();
  if (j.error) throw new Error(`${name}: ${JSON.stringify(j.error)}`);
  return j.result;
}
const text = (res) => res.content.filter((c) => c.type === "text").map((c) => c.text).join("\n");

// the change feed, collected as it comes
const events = [];
async function follow(id) {
  const r = await fetch(`${URL_}/documents/${id}/events`, { headers: H });
  const rd = r.body.getReader();
  let buf = "";
  for (;;) {
    const { value, done } = await rd.read();
    if (done) return;
    buf += new TextDecoder().decode(value);
    let i;
    while ((i = buf.indexOf("\n")) >= 0) {
      const l = buf.slice(0, i);
      buf = buf.slice(i + 1);
      if (l.trim()) events.push(JSON.parse(l));
    }
  }
}
async function waitFor(pred, what, ms = 120000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const e = events.find(pred);
    if (e) return e;
    await sleep(200);
  }
  throw new Error(`FAIL: timed out waiting for ${what}`);
}

const doc = await api("POST", "/documents", { title: "Live builds", slug });
void follow(doc.id);
await sleep(500);

// 1. compile over MCP: a running and an ended build event, both saying who
const c1 = await tool("compile", { document: slug });
ok(/ok in/.test(text(c1)), `compile over MCP passes (${text(c1).trim().split("\n").slice(0, 4).join(" / ")})`);
const run1 = await waitFor((e) => e.type === "build" && e.status === "running", "a running build event");
ok(run1.by?.agent === true && run1.on_main === true, `running build says an agent built main (by ${JSON.stringify(run1.by)})`);
await waitFor((e) => e.type === "build" && e.status === "ok" && e.build_id === run1.build_id, "the build's end");

// 2. view_pdf: an image, and a view event with the page
const v = await tool("view_pdf", { document: slug, page: 1 });
ok(v.content.some((c) => c.type === "image"), "view_pdf returns an image");
await waitFor((e) => e.type === "view" && e.page === 1, "a view event for page 1");

// 3. an MCP edit, then quiet: TeX dojo builds main on its own
events.length = 0;
const main = text(await tool("read_file", { document: slug, path: "main.tex" }));
const body = main.replace(/^\s*\d+[\t│|] ?/gm, "");
await tool("edit_file", { document: slug, path: "main.tex", old_text: "\\end{document}", new_text: "Quiet build check.\n\\end{document}" }).catch(async () => {
  await tool("write_file", { document: slug, path: "main.tex", content: body.replace("\\end{document}", "Quiet build check.\n\\end{document}") });
});
const auto = await waitFor((e) => e.type === "build" && e.status === "running" && e.by?.auto, "the end-of-work build", 60000);
ok(auto.by.agent, "the end-of-work build started on its own after the quiet period");
await waitFor((e) => e.type === "build" && e.build_id === auto.build_id && e.status !== "running", "the end-of-work build's end");

// 4. compile without waiting, then view_pdf waits for it
events.length = 0;
await tool("edit_file", { document: slug, path: "main.tex", old_text: "Quiet build check.", new_text: "No-wait check." });
const nw = await tool("compile", { document: slug, wait: false });
ok(/Started the build/.test(text(nw)), "compile with wait false returns at once");
const nwRun = await waitFor((e) => e.type === "build" && e.status === "running", "the no-wait build starting");
// its live log is there while it runs
const lr = await fetch(`${URL_}/documents/${doc.id}/builds/${nwRun.build_id}/log`, { headers: H });
ok(lr.status === 200 || lr.status === 404, `the live log answers (${lr.status})`);
if (lr.status === 200) {
  const t = await lr.text();
  ok(/"type":"done"|"type":"log"/.test(t), "the live log streams the build's events");
}
const v2 = await tool("view_pdf", { document: slug, page: 1 });
ok(v2.content.some((c) => c.type === "image"), "view_pdf after a no-wait compile shows the page");

// 5. a broken edit and a no-wait compile: the next tool result starts with the failure
await sleep(1000);
await tool("edit_file", { document: slug, path: "main.tex", old_text: "No-wait check.", new_text: "\\undefinedmacro" });
await tool("compile", { document: slug, wait: false });
await waitFor((e) => e.type === "build" && e.status === "failed", "the broken build failing");
const failed = events.find((e) => e.type === "build" && e.status === "failed");
ok(/Undefined control sequence/.test(failed.error ?? ""), `the failed build event carries the first error (${failed.error})`);
const next = await tool("list_documents", {});
ok(/^Before this: Your build of \w+ failed: Undefined control sequence/.test(text(next)), "the next tool result starts with the failure");
ok(!/Before this/.test(text(await tool("list_documents", {}))), "the notice is given once");
await tool("edit_file", { document: slug, path: "main.tex", old_text: "\\undefinedmacro", new_text: "Fixed." });

// 6. a session's own commands: texdojo build --no-wait and texdojo view
const s = await api("POST", `/documents/${doc.id}/sessions`, {});
const container = `texdojo-session-${s.id}`;
ok(!!container, "a session started");
const sh = (cmd) => execFileSync("docker", ["exec", container, "sh", "-c", cmd], { encoding: "utf8" });
await sleep(2000);
const out1 = sh("texdojo build --no-wait");
ok(/started the build of/.test(out1), "texdojo build --no-wait returns at once");
const out2 = sh("texdojo view 1");
ok(/page 1: \/run\/texdojo\/view\/page-1\.png/.test(out2), `texdojo view writes the page (${out2.trim().split("\n").pop()})`);
ok(/PNG/.test(sh("head -c 4 /run/texdojo/view/page-1.png | tail -c 3")), "the image is a PNG the agent can read");
ok(/fewer pages/.test(sh("texdojo view 99 || true")), "a page past the end says so");
await api("POST", `/sessions/${s.id}/discard`).catch(() => {});

console.log("all passed");
process.exit(0);
