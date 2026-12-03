#!/usr/bin/env node
// Broadcast picker: nothing pre-ticked, big summary, delete mode, bulk (>50)
// confirm, stop button. Fixture: docs/commands.org "Broadcast: bulk confirm".
// Usage: node scripts/verify/broadcast-bulk.mjs [--port 3131] [--out DIR]
import fs from 'node:fs';
import path from 'node:path';
const argv = process.argv.slice(2);
const opt = (n, d) => { const i = argv.indexOf(`--${n}`); return i >= 0 && i + 1 < argv.length ? argv[i + 1] : d; };
const PORT = Number(opt('port', process.env.PORT ?? '3131')); const CDP = Number(opt('cdp', '9333'));
const APP = `http://localhost:${PORT}/`; const SEARCH = opt('search', process.env.SEARCH ?? 'k:30040'); const OUT = opt('out', '/tmp/broadcast-bulk-shots'); fs.mkdirSync(OUT, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let page = null; for (let i = 0; i < 40 && !page; i++) { try { const tabs = await (await fetch(`http://localhost:${CDP}/json`)).json(); page = tabs.find((t) => t.type === 'page'); } catch {} if (!page) await sleep(250); }
if (!page) { console.error('FAIL cdp'); process.exit(2); }
const ws = new WebSocket(page.webSocketDebuggerUrl); await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
let seq = 0; const pending = new Map(); ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.id && pending.has(d.id)) { pending.get(d.id)(d); pending.delete(d.id); } };
const send = (method, params = {}) => new Promise((r) => { const id = ++seq; pending.set(id, r); ws.send(JSON.stringify({ id, method, params })); });
const ev = async (expr) => { const r = await send('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true }); if (r.result?.exceptionDetails) return { __err: r.result.exceptionDetails.text }; return r.result?.result?.value ?? null; };
const rectOf = async (js) => ev(`(()=>{const e=(${js}); if(!e) return null; e.scrollIntoView({block:'center'}); const r=e.getBoundingClientRect(); if(!r.width||!r.height) return null; return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);
const mouse = (type, x, y, extra = {}) => send('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1, ...extra });
const clickAt = async (r) => { if (!r) return false; await mouse('mouseMoved', r.x, r.y, { button: 'none' }); await mouse('mousePressed', r.x, r.y); await mouse('mouseReleased', r.x, r.y); return true; };
const clickJs = async (js) => clickAt(await rectOf(js));
const byText = (sel, re) => `[...document.querySelectorAll(${JSON.stringify(sel)})].find(b=>${re}.test(b.textContent.replace(/\\s+/g,' ').trim()))`;
const count = (sel) => ev(`document.querySelectorAll(${JSON.stringify(sel)}).length`);
const waitFor = async (sel, tries = 30, every = 300) => { for (let i = 0; i < tries; i++) { if ((await count(sel)) > 0) return true; await sleep(every); } return false; };
let shotN = 0; const shot = async (name) => { const r = await send('Page.captureScreenshot', { format: 'png' }); if (r.result?.data) fs.writeFileSync(path.join(OUT, `${String(++shotN).padStart(2, '0')}-${name}.png`), Buffer.from(r.result.data, 'base64')); };
const results = []; const check = (name, ok, detail = '') => { results.push({ name, ok }); console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ' — ' + detail : ''}`); return ok; };
await send('Runtime.enable'); await send('Page.enable');
const RELAY = opt('relay', 'theforest.nostr1.com');
const text = (sel) => ev(`(document.querySelector(${JSON.stringify(sel)})?.textContent ?? '').replace(/\\s+/g,' ').trim()`);
const openPicker = async () => {
	// The tools sheet may still be open from last time — Tools toggles it.
	if (!(await rectOf(byText('button', /⇡ broadcast/)))) { await clickJs(`document.querySelector('button[title^="Tools"]')`); await sleep(700); }
	await clickJs(byText('button', /⇡ broadcast/));
	return waitFor('.bk-modal .bk-list li', 30, 300);
};
const tickRelay = () => clickJs(byText('.bk-sec label', new RegExp(RELAY.replace(/\./g, '\\.'))));

await send('Page.navigate', { url: APP }); await sleep(3500);
await ev(`(()=>{document.querySelectorAll('.rf-action--ghost, .rf-close, .dt-skip').forEach(b=>b.click());})()`); await sleep(800);
await clickJs(`document.querySelector('.rail--research')`); await sleep(900);
await ev(`(()=>{const i=document.querySelector('.search-panel input, input[placeholder*=exact], .search-input input'); const s=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set; s.call(i,${JSON.stringify(SEARCH)}); i.dispatchEvent(new Event('input',{bubbles:true})); i.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));})()`); await sleep(2500);
await waitFor('.result-title'); await clickJs(`document.querySelector('.result-title')`); await sleep(1200);
await clickJs(byText('[role=dialog] button', /Read publication/)); await sleep(3000);
check('reader-open', await waitFor('.pane__body--reader'));
check('modal-open', await openPicker());
await sleep(400);

// 1. Nothing pre-ticked.
const rows = await count('.bk-list .bk-row');
check('no-event-ticked', (await count('.bk-list input:checked')) === 0, `${rows} rows`);
check('no-relay-ticked', (await count('.bk-sec input:checked')) === 0);
check('go-disabled', await ev(`document.querySelector('.bk-go').disabled`));
check('summary-empty', /^0 events → 0 relays/.test(await text('.bk-count')) && /nothing will be sent/.test(await text('.bk-dest')), await text('.bk-target'));
await shot('opened');

// 2. Broadcast all → bulk confirm → cancel.
await clickJs(byText('.bk-bar button', /^all$/)); await tickRelay(); await sleep(300);
const summ = await text('.bk-count');
check('summary-armed', new RegExp(`^${rows} events → 1 relay$`).test(summ) && (await count('.bk-target--armed')) === 1, summ);
await shot('armed');
await clickJs(`document.querySelector('.bk-go')`);
check('bulk-confirm', await waitFor('.rf-bulk', 30, 200), await text('.rf-bulk'));
check('bulk-question', new RegExp(`Are you sure you want to broadcast ${rows} events to 1 relay`).test(await text('.rf-bulk')), await text('.rf-bulk'));
check('picker-yields', await ev(`getComputedStyle(document.querySelector('.bk-backdrop')).visibility === 'hidden'`));
await send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13 }); await sleep(400);
check('enter-does-not-confirm', (await count('.rf-bulk')) === 1);
await shot('bulk-confirm');
await clickJs(`document.querySelector('.rf-action--ghost')`); await sleep(800);
check('cancel-nothing-sent', /cancelled/.test(await text('.bk-err')), await text('.bk-err'));

// 3. Again → yes → stop from the picker (the toast sits under it).
await clickJs(`document.querySelector('.bk-go')`); await waitFor('.rf-bulk', 30, 200);
await clickJs(`document.querySelector('.rf-action--primary')`);
check('stop-button', await waitFor('.bk-stop', 40, 100));
check('toast-stop-too', await waitFor('.toast__btn--stop', 20, 100));
await shot('sending');
await clickJs(`document.querySelector('.bk-stop')`);
const resultUp = await waitFor('.bk-result li', 40, 250);
check('stopped', resultUp && /stopped by you/.test(await text('.bk-result')), await text('.bk-result'));
check('picker-free', (await count('.bk-stop')) === 0 && !(await ev(`document.querySelector('.bk-mode-btn').disabled`)));
await shot('stopped');

// 3b. "Yes + don't ask again for these relays" → engine `bulk` set; the next
//     bulk send to them goes out without the question. Picker pre-ticks nothing.
const bulkUrls = () => ev(`fetch('/api/v1/relays').then(r=>r.json()).then(c=>(c.bulk?.urls??[]).join(' '))`);
const setBulk = (on) => ev(`fetch('/api/v1/config/update',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({${on ? 'add_relay' : 'remove_relay'}:{set:'bulk',url:'wss://${RELAY}'}})}).then(r=>r.ok)`);
await setBulk(false);
await clickJs(`document.querySelector('.bk-go')`); await waitFor('.rf-bulk', 30, 200);
check('trust-button', /don't ask again/.test(await text('.rf-action--default')), await text('.rf-action--default'));
await shot('bulk-trust-button');
await clickJs(`document.querySelector('.rf-action--default')`);
await waitFor('.bk-stop', 40, 100); await clickJs(`document.querySelector('.bk-stop')`); await waitFor('.bk-result li', 40, 250);
await sleep(500);
check('trust-saved', new RegExp(RELAY).test(await bulkUrls()), await bulkUrls());
await clickJs(`document.querySelector('.bk-x')`); await sleep(400);
await openPicker(); await sleep(400);
check('nothing-preticked', (await count('.bk-sec input:checked')) === 0 && (await count('.bk-list input:checked')) === 0, await text('.bk-sec'));
await clickJs(byText('.bk-bar button', /^all$/)); await tickRelay(); await sleep(300);
await clickJs(`document.querySelector('.bk-go')`);
const asked = await waitFor('.rf-bulk', 8, 250);
check('trusted-skips-ask', !asked && (await waitFor('.bk-stop', 20, 100)));
await shot('trusted-sending');
if ((await count('.bk-stop')) > 0) { await clickJs(`document.querySelector('.bk-stop')`); await waitFor('.bk-result li', 40, 250); }
if (asked) await clickJs(`document.querySelector('.rf-action--ghost')`);
await setBulk(false); await sleep(300);
check('trust-removed', !new RegExp(RELAY).test(await bulkUrls()));
await clickJs(`document.querySelector('.bk-x')`); await sleep(400);
await openPicker(); await sleep(400);

// 4. Delete mode: own only, asks before signing, then signs + sends.
await clickJs(byText('.bk-mode-btn', /^delete$/)); await sleep(300);
check('delete-resets', (await count('.bk-list input:checked')) === 0 && (await count('.bk-sec input:checked')) === 0);
const foreignDisabled = await count('.bk-list input:disabled');
check('foreign-disabled', foreignDisabled >= 1, `${foreignDisabled} disabled`);
await clickJs(byText('.bk-bar button', /^all$/)); await tickRelay(); await sleep(300);
const own = rows - foreignDisabled;
check('delete-summary', new RegExp(`^delete ${own} events → 1 relay$`).test(await text('.bk-count')), await text('.bk-count'));
await shot('delete-armed');
await clickJs(`document.querySelector('.bk-go')`);
check('delete-bulk-confirm', await waitFor('.rf-bulk', 30, 200) && new RegExp(`Are you sure you want to send \\d+ deletion events to request deletions for ${own} events on 1 relay\\?`).test(await text('.rf-bulk')), await text('.rf-bulk'));
check('delete-limit-note', /≤ \d+ tags per deletion event — (default 100|.* reports max)/.test(await text('.rf-bulk-note')), await text('.rf-bulk-note'));
await shot('delete-confirm');
await clickJs(`document.querySelector('.rf-action--primary')`);
check('delete-result', await waitFor('.bk-result li', 120, 250) && /rejected|accepted/.test(await text('.bk-result')) && !/stopped/.test(await text('.bk-result')) && /deletion events for \d+ events · ≤ \d+ tags each/.test(await text('.bk-result')), await text('.bk-result'));
await shot('delete-done');

// 5. Event menu → Delete… opens the picker already in delete mode, nothing ticked.
await clickJs(`document.querySelector('.bk-x')`); await sleep(400);
await clickJs(`document.querySelector('button[title^="Open this publication"]')`); await sleep(1500);
check('menu-delete-item', (await count('.evm__action--danger')) === 1, await text('.evm__action--danger'));
await clickJs(`document.querySelector('.evm__action--danger')`);
check('menu-opens-delete', (await waitFor('.bk-modal .bk-list li', 30, 300)) && /delete/.test(await text('.bk-mode-btn--on')), await text('.bk-mode-btn--on'));
check('menu-nothing-ticked', (await count('.bk-list input:checked')) === 0 && (await count('.bk-sec input:checked')) === 0);
await shot('menu-delete');
ws.close();
const failed = results.filter((r) => !r.ok).length;
console.log(`\n${results.length - failed}/${results.length} passed · screenshots in ${OUT}`);
process.exit(failed ? 1 : 0);
