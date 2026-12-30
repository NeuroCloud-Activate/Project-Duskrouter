#!/usr/bin/env node
// B29 fake JEV (loopback judge): DuskRouter POSTs {model,state,questions} to
// the configured jevUrl and expects {answers:{tier:{choice,probabilities},
// struggle:{noul}}}. Counts calls so scenarios can assert "0 JEV calls" for
// tool-loop (3) and title (4). Tier is chosen by the driver via /__tier, or
// from the request state heuristic (migration/design -> COMPLEX, else SIMPLE).
// Control endpoints (no auth): GET /__jev/log, POST /__jev/reset, POST /__tier {tier}.
// Listens on 127.0.0.1:$JEV_PORT (default 18013).
const http = require('http');

const PORT = Number(process.env.JEV_PORT || 18013);
let forcedTier = null;
const calls = [];

const TIER_ORDER = ['SIMPLE', 'MEDIUM', 'COMPLEX', 'REASONING'];

function pickTier(state) {
  if (forcedTier) return forcedTier;
  const s = String(state || '').toLowerCase();
  if (s.includes('migration') || s.includes('design') || s.includes('architecture')) return 'COMPLEX';
  if (s.includes('explain') || s.includes('review')) return 'MEDIUM';
  return 'SIMPLE';
}

const server = http.createServer((req, res) => {
  const chunks = [];
  req.on('data', (c) => chunks.push(c));
  req.on('end', () => {
    const raw = Buffer.concat(chunks).toString('utf8');
    let body = null;
    try { body = raw ? JSON.parse(raw) : null; } catch {}

    if (req.url === '/__jev/log') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ count: calls.length, calls: calls.slice(-50) }));
      return;
    }
    if (req.url === '/__jev/reset') {
      calls.length = 0;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    if (req.url === '/__tier') {
      forcedTier = (body && body.tier) || null;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ tier: forcedTier }));
      return;
    }

    // Judge endpoint: POST {model,state,questions:{tier|struggle}}.
    calls.push({ t: Date.now(), url: req.url, model: body && body.model, stateLen: body && body.state ? String(body.state).length : 0, questionKeys: body && body.questions ? Object.keys(body.questions) : null });
    const isStruggle = body && body.questions && body.questions.struggle;
    const isTier = body && body.questions && body.questions.tier;
    res.writeHead(200, { 'content-type': 'application/json' });
    if (isStruggle && !isTier) {
      res.end(JSON.stringify({ answers: { struggle: { noul: 0.05 } } }));
      return;
    }
    const tier = pickTier(body && body.state);
    const probs = {};
    for (const t of TIER_ORDER) probs[t] = t === tier ? 0.85 : 0.05;
    res.end(JSON.stringify({ answers: { tier: { choice: tier, probabilities: probs } } }));
  });
});

server.listen(PORT, '127.0.0.1', () => console.log(`fake-jev up on 127.0.0.1:${PORT}`));
