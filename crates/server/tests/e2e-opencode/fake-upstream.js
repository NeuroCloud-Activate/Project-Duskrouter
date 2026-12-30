#!/usr/bin/env node
// B29 fake upstream (wiremock-in-Node): an OpenAI-compatible provider DuskRouter
// routes to. Logs every request (headers + truncated body) to a JSONL file and
// serves scripted SSE. Mode is set by the driver per scenario via /__mode.
//
// Modes:
//   chat        - plain text answer + usage frame (default)
//   chattools   - first emits one bash tool call, then (when a tool result is
//                 present in the history) a final answer
//   fail500     - one pre-byte 500 (DuskRouter pre-commit failover should retry
//                 the next candidate / or the same one after the failure)
//   overflow400 - 400 with a context-overflow body (scenario 6; counted)
//   once400     - every request gets 400 + x-should-retry:false style body
// Control endpoints (no auth): POST /__mode {mode}, GET /__log, POST /__reset.
// FAKE_LOG env: JSONL path. Listens on 127.0.0.1:$FAKE_PORT (default 8911).
const http = require('http');
const fs = require('fs');
const path = require('path');

const LOG = process.env.FAKE_LOG || path.join(__dirname, 'fake-upstream.jsonl');
const PORT = Number(process.env.FAKE_PORT || 8911);
let mode = 'chat';
let seq = 0;
const counts = {};

function log(obj) {
  try { fs.appendFileSync(LOG, JSON.stringify(obj) + '\n'); } catch {}
}

function sse(res, frames) {
  res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
  for (const f of frames) res.write(typeof f === 'string' ? f : 'data: ' + JSON.stringify(f) + '\n\n');
  res.end();
}

function chatTool(id, name, args, model) {
  return {
    id: 'chatcmpl-' + id, object: 'chat.completion.chunk', created: 1730000000,
    model: model || 'fake-model',
    choices: [{
      index: 0,
      delta: {
        role: 'assistant',
        tool_calls: [{ index: 0, id, type: 'function', function: { name, arguments: JSON.stringify(args) } }],
      },
      finish_reason: null,
    }],
  };
}

function chatFinal(text, model) {
  return {
    id: 'chatcmpl-final', object: 'chat.completion.chunk', created: 1730000000,
    model: model || 'fake-model',
    choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }],
  };
}

// Final chunk with finish_reason "stop" — OpenCode 2.6.6 treats a stream
// ending without finish_reason as an error ("stream ended without
// finish_reason"), which aborted early turns and starved compaction.
function chatStop(model) {
  return {
    id: 'chatcmpl-stop', object: 'chat.completion.chunk', created: 1730000000,
    model: model || 'fake-model',
    choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
  };
}

function chatUsage(model) {
  return {
    id: 'chatcmpl-u', object: 'chat.completion.chunk', created: 1730000000,
    model: model || 'fake-model',
    choices: [],
    usage: {
      prompt_tokens: 1200, completion_tokens: 40, total_tokens: 1240,
      prompt_tokens_details: { cached_tokens: 900, cache_write_tokens: 120 },
      completion_tokens_details: { reasoning_tokens: 12 },
      cost: 0.00777,
    },
  };
}

// OpenCode compaction prompt marker (summarize instruction + "Do not
// continue the task or call tools"). The compaction turn needs a
// template-shaped summary or OpenCode rejects it ("did not match the
// required template") and no <conversation-checkpoint> is ever produced.
function bodyIsCompaction(body) {
  const text = JSON.stringify((body && body.messages) || []);
  return text.includes('Do not continue the task or call tools')
    || text.includes('MUST summarize the conversation')
    || text.includes('Update the existing checkpoint');
}

const COMPACTION_SUMMARY = [
  '## Objective',
  '- E2E probe session: say hello, run a failing command, continue after compaction.',
  '',
  '## Requirements',
  '- (none)',
  '',
  '## Decisions',
  '- (none)',
  '',
  '## Work State',
  '### Completed',
  '- Ran the probe turns.',
  '',
  '### Active',
  '- Continue after compaction.',
  '',
  '### Blocked',
  '- (none)',
  '',
  '## Next Move',
  '1. Continue after compaction.',
  '',
  '## Relevant Files',
  '- (none)',
  '',
  '## Important Context',
  '- (none)',
].join('\n');

function bodyHasToolResult(body) {
  const msgs = (body && Array.isArray(body.messages)) ? body.messages : [];
  return msgs.some((m) => m && m.role === 'tool')
    || JSON.stringify(body || {}).includes('"role":"tool"')
    || JSON.stringify(body || {}).includes('"type":"tool_result"');
}

const server = http.createServer((req, res) => {
  const chunks = [];
  req.on('data', (c) => chunks.push(c));
  req.on('end', () => {
    const raw = Buffer.concat(chunks).toString('utf8');
    let body = null;
    try { body = raw ? JSON.parse(raw) : null; } catch {}

    if (req.url === '/__mode') {
      mode = (body && body.mode) || mode;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ mode }));
      return;
    }
    if (req.url === '/__log') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ counts, mode, seq }));
      return;
    }
    if (req.url === '/__reset') {
      for (const k of Object.keys(counts)) delete counts[k];
      try { fs.rmSync(LOG, { force: true }); } catch {}
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    if (req.method === 'GET' || (req.url || '').endsWith('/models')) {
      log({ t: Date.now(), url: req.url, method: req.method, headers: req.headers, bodyKeys: body ? Object.keys(body) : null });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        object: 'list',
        data: [
          // `api` so catalog-built Go-kind candidates stay eligible (§30:
          // unknown api keeps model ineligible; mock is chat-native).
          { id: 'fake-model', object: 'model', owned_by: 'fake', api: 'chat-completions' },
          { id: 'fake-model-b', object: 'model', owned_by: 'fake', api: 'chat-completions' },
          { id: 'fake-tiny', object: 'model', owned_by: 'fake', api: 'chat-completions' },
        ],
      }));
      return;
    }

    seq++;
    const record = {
      n: seq, t: Date.now(), mode, url: req.url, method: req.method,
      headers: req.headers,
      body: body ? {
        keys: Object.keys(body), model: body.model, stream: body.stream,
        prompt_cache_key: body.prompt_cache_key,
        cache_control_top: body.cache_control,
        tools: Array.isArray(body.tools) ? body.tools.length : body.tools,
        toolNames: Array.isArray(body.tools) ? body.tools.map((t) => t.function?.name || t.name) : undefined,
        msgs: Array.isArray(body.messages)
          ? body.messages.map((m) => ({ role: m.role, hasToolCalls: !!m.tool_calls, text: String(m.content ?? '').slice(0, 1500) }))
          : undefined,
      } : null,
    };
    log(record);
    counts[req.url || ''] = (counts[req.url || ''] || 0) + 1;

    const model = (body && body.model) || 'fake-model';

    if (mode === 'fail500') {
      res.writeHead(500, { 'content-type': 'application/json', 'x-dr-attempt': String(seq) });
      res.end(JSON.stringify({ error: { message: 'synthetic pre-byte 500', type: 'server_error' } }));
      return;
    }
    if (mode === 'overflow400') {
      res.writeHead(400, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        error: {
          message: 'This model maximum context length is 8192 tokens. However, your request (10000 tokens)',
          type: 'invalid_request_error', code: 'context_length_exceeded',
        },
      }));
      return;
    }
    if (mode === 'once400') {
      res.writeHead(400, { 'content-type': 'application/json', 'x-should-retry': 'false' });
      res.end(JSON.stringify({ error: { message: 'synthetic 400 (no retry)', type: 'invalid_request_error' } }));
      return;
    }

    if (bodyIsCompaction(body)) {
      sse(res, [chatFinal(COMPACTION_SUMMARY, model), chatStop(model), chatUsage(model), 'data: [DONE]\n\n']);
      return;
    }
    const hasToolResult = bodyHasToolResult(body);
    if (mode === 'chattools' || hasToolResult) {
      if (hasToolResult) {
        sse(res, [chatFinal('CHAT FINAL ANSWER', model), chatStop(model), chatUsage(model), 'data: [DONE]\n\n']);
      } else {
        sse(res, [chatTool('call_1', 'bash', { command: 'node -e "process.exit(3)"' }, model), chatUsage(model), 'data: [DONE]\n\n']);
      }
      return;
    }
    sse(res, [chatFinal('CHAT PLAIN ANSWER', model), chatStop(model), chatUsage(model), 'data: [DONE]\n\n']);
  });
});

server.listen(PORT, '127.0.0.1', () => console.log(`fake-upstream up on 127.0.0.1:${PORT} log=${LOG}`));
