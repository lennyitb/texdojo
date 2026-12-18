// agentd: runs one Claude conversation (a TeX dojo "run") inside a session
// container. The server starts it with `docker exec` and talks to it in JSON
// lines:
//
//   stdin   {"type":"user","text":"..."}       a message (the first starts the run)
//           {"type":"interrupt"}               stop the current turn, keep the run
//           {"type":"model","model":"...","effort":"..."}  switch model and/or effort
//           {"type":"stop"}                    end the run after the current turn
//   stdout  {"sdk":{...}}                      every Claude Agent SDK message, as-is
//           {"agentd":{"event":"..."}}         ready | accepted | rejected | turn_end
//                                              | interrupted | model | stderr | error | exit
//
// It reaches nothing but the TeX dojo model gateway (ANTHROPIC_BASE_URL), with
// a placeholder token that only works for this run.
import { query } from '@anthropic-ai/claude-agent-sdk';
import fs from 'node:fs';
import readline from 'node:readline';

const cfg = JSON.parse(process.env.AGENTD_CONFIG || '{}');
// The server stops a run that outlives its time limit with SIGTERM.
try {
  fs.writeFileSync('/tmp/texdojo-agentd.pid', String(process.pid));
} catch {}
process.on('SIGTERM', () => {
  event('exit', { reason: 'terminated' });
  process.exit(143);
});
const write = (o) => process.stdout.write(JSON.stringify(o) + '\n');
const event = (e, extra = {}) => write({ agentd: { event: e, ...extra } });

// Messages waiting for the SDK, and the state of the conversation.
const queue = [];
let wake = null;
let closed = false;
let inTurn = false;
let interrupted = false;

function close() {
  closed = true;
  wake?.();
}

async function* prompts() {
  for (;;) {
    while (queue.length) {
      inTurn = true;
      yield queue.shift();
    }
    if (closed) return;
    await new Promise((r) => (wake = r));
    wake = null;
  }
}

function userMessage(text) {
  return { type: 'user', message: { role: 'user', content: text }, parent_tool_use_id: null, session_id: '' };
}

// Spelling: TeX dojo won't let Claude leave new misspellings in the document's prose
// (src/spell/guard.rs). After a change it says which words; a turn can't end while
// some remain, though after a few tries it lets go rather than loop.
const SPELL_TOOLS = 'Edit|Write|MultiEdit|NotebookEdit|Bash';
const SPELL_STOP_TRIES = 3;
let spellStops = 0;
async function spelling() {
  const base = process.env.ANTHROPIC_BASE_URL;
  if (!base) return null;
  try {
    const r = await fetch(base.replace(/\/$/, '') + '/texdojo/spell', {
      method: 'POST',
      headers: { 'x-api-key': process.env.ANTHROPIC_API_KEY || '' },
      signal: AbortSignal.timeout(20000),
    });
    if (!r.ok) return null;
    return (await r.json()).message || null;
  } catch {
    return null;
  }
}
const hooks = {
  PostToolUse: [
    {
      matcher: SPELL_TOOLS,
      hooks: [
        async () => {
          const message = await spelling();
          return message ? { hookSpecificOutput: { hookEventName: 'PostToolUse', additionalContext: message } } : {};
        },
      ],
    },
  ],
  Stop: [
    {
      hooks: [
        async () => {
          if (spellStops >= SPELL_STOP_TRIES) return {};
          const message = await spelling();
          if (!message) return {};
          spellStops++;
          return { decision: 'block', reason: message };
        },
      ],
    },
  ],
};

const disallowed = ['WebFetch', 'CronCreate', 'CronDelete', 'CronList', 'ScheduleWakeup', 'RemoteTrigger'];
if (!cfg.webSearch) disallowed.push('WebSearch');

const q = query({
  prompt: prompts(),
  options: {
    cwd: '/work',
    model: cfg.model,
    effort: cfg.effort || undefined,
    resume: cfg.resume || undefined,
    maxTurns: cfg.maxTurns || 100,
    maxBudgetUsd: cfg.maxBudgetUsd || undefined,
    permissionMode: 'bypassPermissions',
    allowDangerouslySkipPermissions: true,
    settingSources: [],
    disallowedTools: disallowed,
    hooks,
    systemPrompt: { type: 'preset', preset: 'claude_code', append: cfg.systemAppend || '' },
    // LaTeX builds run long: keep commands in the foreground for up to 10 minutes
    env: { ...process.env, BASH_DEFAULT_TIMEOUT_MS: '600000', BASH_MAX_TIMEOUT_MS: '1800000' },
    stderr: (d) => event('stderr', { text: String(d).slice(0, 4000) }),
  },
});

readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  let m;
  try {
    m = JSON.parse(line);
  } catch {
    return event('error', { message: 'agentd: input is not JSON' });
  }
  try {
    if (m.type === 'user') {
      spellStops = 0;
      if (closed) return event('rejected', { id: m.id ?? null, reason: 'the run has finished' });
      queue.push(userMessage(String(m.text ?? '')));
      event('accepted', { id: m.id ?? null, queued: inTurn });
      wake?.();
    } else if (m.type === 'interrupt') {
      if (inTurn) {
        interrupted = true;
        await q.interrupt();
      }
      event('interrupted', { in_turn: inTurn });
    } else if (m.type === 'model') {
      if (m.model) await q.setModel(m.model);
      if (m.effort) await q.applyFlagSettings({ effortLevel: m.effort });
      event('model', { model: m.model ?? null, effort: m.effort ?? null });
    } else if (m.type === 'stop') {
      if (inTurn) {
        interrupted = false;
        await q.interrupt();
      }
      queue.length = 0;
      close();
    }
  } catch (e) {
    event('error', { message: String(e?.message ?? e) });
  }
}).on('close', close);

event('ready', { model: cfg.model, effort: cfg.effort || null, resume: cfg.resume || null });
let exitReason = 'done';
try {
  for await (const msg of q) {
    write({ sdk: msg });
    if (msg.type === 'result') {
      // Messages sent during a turn are folded into that turn by the SDK, so a
      // result answers everything handed over so far.
      const wasInterrupted = interrupted;
      interrupted = false;
      inTurn = queue.length > 0;
      event('turn_end', {
        session_id: msg.session_id,
        subtype: msg.subtype,
        interrupted: wasInterrupted,
        idle: !inTurn,
      });
      // Claude finished and nothing else is queued: the run is over, unless the
      // person interrupted it to say something else.
      if (!inTurn && !wasInterrupted) close();
    }
  }
} catch (e) {
  // The SDK ends with an error after a failed or stopped turn; a stop asked for
  // by the person is not a failure.
  if (closed) {
    exitReason = 'stopped';
  } else {
    exitReason = 'error';
    event('error', { message: String(e?.message ?? e) });
  }
}
event('exit', { reason: exitReason });
process.exit(0);
