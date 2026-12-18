// Page lookups end to end: locate over MCP (lines, labels, figures, the float list),
// line numbers mapped through edits made after the build, compile's "changes since"
// summary, view_pdf's `at`, and the session commands `texdojo where` / `texdojo view <line>`.
//
// Needs a running server with a compile image and Docker (see README.md), then:
//   TEXDOJO_URL=http://127.0.0.1:8080 TEXDOJO_TOKEN=... node tests/e2e/locate.mjs

import { execFileSync } from "node:child_process";

const URL_ = process.env.TEXDOJO_URL ?? "http://127.0.0.1:8080";
const TOKEN = process.env.TEXDOJO_TOKEN ?? "testtoken-0123456789abcdef";
const H = { Authorization: `Bearer ${TOKEN}` };
const slug = `loc${Date.now() % 100000}`;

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

const para = (w) => `${w} ` + "The quick brown fox jumps over the lazy dog again and again. ".repeat(12);
// three pages, one section each; figure a floats on page 1, figure b on page 3
const src = [
  "\\documentclass{article}",
  "\\begin{document}",
  "\\section{One}",
  para("Alpha"),
  "",
  "\\begin{figure}[h]",
  "\\centering\\rule{4cm}{2cm}",
  "\\caption{First box}",
  "\\label{fig:a}",
  "\\end{figure}",
  "\\newpage",
  "\\section{Two}",
  para("Bravo"),
  "",
  para("Charlie"),
  "\\newpage",
  "\\section{Three}",
  para("Delta"),
  "\\begin{figure}[h]",
  "\\centering\\rule{4cm}{2cm}",
  "\\caption{Second box with a longer caption}",
  "\\label{fig:b}",
  "\\end{figure}",
  "\\end{document}",
  "",
].join("\n");
const lineOf = (s, w) => s.split("\n").findIndex((l) => l.startsWith(w)) + 1;

const doc = await api("POST", "/documents", { title: "Page lookups", slug });
await tool("write_file", { document: slug, path: "main.tex", content: src });
const c1 = await tool("compile", { document: slug });
ok(/ok in/.test(text(c1)), "first compile passes");

const loc = async (at) => text(await tool("locate", at === undefined ? { document: slug } : { document: slug, at }));
const list = await loc();
ok(/figure 1 · fig:a · main\.tex:6-10 · page 1 · "First box"/.test(list), `locate lists figure 1 (${list.split("\n")[1]})`);
ok(/figure 2 · fig:b · main\.tex:19-23 · page 3/.test(list), "and figure 2 on page 3");
ok(/^main\.tex:13 is on page 2/.test(await loc("main.tex:13")), "a line of section two is on page 2");
ok(/^main\.tex:13-18 is on pages 2-3/.test(await loc("main.tex:13-18")), "a range spans pages 2-3");
ok(/main\.tex:14 is on page 2/.test(await loc("main.tex:14")), "a blank line gives the paragraph it ends");
ok(/^figure 2 \(fig:b, main\.tex:19-23\) is on page 3/.test(await loc("fig:b")), "a label finds its figure");
ok(/^figure 1 .* page 1/.test(await loc("figure 1")), "\"figure 1\" works");
ok(/^figure 2 /.test(await loc("longer caption")), "caption words work");
ok(/main\.tex:18 is on page 3/.test(await loc("Delta The quick")), "words of the text work");

// edit above everything without compiling: line numbers follow the working copy
await tool("edit_file", { document: slug, path: "main.tex", old_text: "\\section{One}", new_text: "Intro line.\n\n\\newpage\n\\section{One}" });
const moved = await loc(`main.tex:${13 + 3}`);
ok(/^main\.tex:16 is on page 2/.test(moved), `lines added since the build shift the answer (${moved})`);
ok(/changed after the build/.test(await loc("main.tex:3")), "a line added after the build says so");
ok(/main\.tex:9-13\) is on page 1/.test(await loc("fig:a")), "a figure's lines follow the working copy");

// compile: the summary lists where the change went and what moved
const c2 = text(await tool("compile", { document: slug }));
ok(/Changes since the build of \w+:/.test(c2), "compile reports the changes");
ok(/main\.tex lines 3-5 → page 1/.test(c2), `the changed lines are on page 1 (${c2.match(/main\.tex lines[^\n]*/)?.[0]})`);
ok(/figure 1 \(fig:a\) moved from page 1 to page 2/.test(c2), "the moved figure is named");
ok(/The PDF went from 3 to 4 pages/.test(c2), "and the page count");

// view_pdf at: renders the page the label is on
const v = await tool("view_pdf", { document: slug, at: "fig:b" });
ok(v.content.some((c) => c.type === "image"), "view_pdf at renders an image");
ok(/figure 2 \(fig:b, main\.tex:22-26\) is on page 4[\s\S]*Page 4 of 4/.test(text(v)), `view_pdf at shows page 4 (${text(v).replace(/\n/g, " / ")})`);
const bad = await tool("view_pdf", { document: slug, at: "fig:nope" });
ok(bad.isError, "an unknown label is an error");

// the session commands
const s = await api("POST", `/documents/${doc.id}/sessions`, {});
const container = `texdojo-session-${s.id}`;
const sh = (cmd) => execFileSync("docker", ["exec", container, "sh", "-c", cmd], { encoding: "utf8" });
await sleep(2000);
ok(/^figure 1 \(fig:a, main\.tex:9-13\) is on page 2/.test(sh("texdojo where fig:a")), "texdojo where finds a label");
ok(/Figures and tables in the build/.test(sh("texdojo where")), "texdojo where alone lists them");
const vw = sh("texdojo view main.tex:16");
ok(/main\.tex:16 is on page 3[\s\S]*page 3: \/run\/texdojo\/view\/page-3\.png/.test(vw), `texdojo view <line> renders that page (${vw.trim().replace(/\n/g, " / ")})`);
// an edit in the working copy only (not saved): mapped too
sh("sed -i 's/^Intro line\\./Intro line.\\nAnother.\\nAnd another./' /work/main.tex");
ok(/^main\.tex:18 is on page 3/.test(sh("texdojo where main.tex:18")), "unsaved working-copy edits are mapped");
await api("POST", `/sessions/${s.id}/discard`).catch(() => {});

console.log("all passed");
process.exit(0);
