#!/usr/bin/env node
// Any-kind publications, menu contents and the link popup (feat/publication-any-kind):
// isolated engine on a local relay holding the docs/commands.org "Publication of
// any kind" fixture; chromium on :9333.
// Fixture: scripts/verify/any-kind-fixture.sh. Usage: node scripts/verify/any-kind.mjs --coord 30040:<pk>:course [--port 3131] [--out DIR]
import fs from 'node:fs';
import path from 'node:path';
const argv = process.argv.slice(2);
const opt = (n, d) => { const i = argv.indexOf(`--${n}`); return i >= 0 && i + 1 < argv.length ? argv[i + 1] : d; };
const PORT = Number(opt('port', process.env.PORT ?? '3131')); const CDP = Number(opt('cdp', '9333'));
const APP = `http://localhost:${PORT}/`; const SEARCH = opt('search', process.env.SEARCH ?? 'k:30040'); const OUT = opt('out', '/tmp/any-kind-shots'); fs.mkdirSync(OUT, { recursive: true });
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
await send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });
await send('Page.navigate', { url: APP }); await sleep(3500);
await ev(`(()=>{document.querySelectorAll('.rf-action--ghost, .rf-close, .dt-skip').forEach(b=>b.click());})()`); await sleep(800);
const COORD = opt('coord', '');
// window.open is recorded, not run: the test never leaves the machine.
await ev(`window.__opened=[]; window.open=(u)=>{window.__opened.push(u);return null}`);
await clickJs(`document.querySelector('.rail--research')`); await sleep(700);
const [, pk, d] = COORD.split(':');
await ev(`(()=>{const i=document.querySelector('.search-panel input, .search-input input'); const s=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set; s.call(i,'k:30040 d:${d} by:${pk}'); i.dispatchEvent(new Event('input',{bubbles:true})); i.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true}))})()`);
await waitFor('.result-title'); await clickJs(`document.querySelector('.result-title')`); await sleep(1500);

// The menu: one chip per kind found in the tree.
const chips = () => ev(`[...document.querySelectorAll('.evm__att-chips')].at(-1)?.textContent.replace(/\\s+/g,' ').trim() ?? ''`);
const c = await chips();
check('menu-contents', /in this publication/.test(c) && /video 21 1/.test(c) && /video 34235 1/.test(c) && /poll 1/.test(c) && /not fetched 1/.test(c), c);
await shot('menu');
await clickJs(byText('.evm__att-chip', /^poll/)); await sleep(1200);
check('chip-opens-event', /poll/.test(await ev(`document.querySelector('.evm__kind')?.textContent ?? ''`)));
check('listed-event-knows-its-publication', /Step one/.test(await ev(`document.querySelector('.evm__att-pub')?.textContent ?? ''`)));
await shot('poll-menu');
await ev(`document.querySelector('.evm__close').click()`); await sleep(300);
await clickJs(`document.querySelector('.result-title')`); await sleep(900);
await clickJs(byText('[role=dialog] button', /Read publication/)); await sleep(2500);
check('reader-open', await waitFor('.pane__body--reader'));

// The scroll view: everything in tag order.
await ev(`[...document.querySelectorAll('.pane__body--reader button, .pane button')].find(b=>/^(scroll|continuous)/i.test(b.textContent.trim())||/continuous|scroll view/i.test(b.title))?.click()`); await sleep(900);
await clickJs(byText('.pane__body--reader button', /^tree$/)); await sleep(500);
await clickJs(`document.querySelector('.depth-knob__val').nextElementSibling`); await sleep(2000);
for (let i = 0; i < 4; i++) { await ev(`document.querySelectorAll('.cv-index__main[aria-expanded=false]:not(:disabled)').forEach(b=>b.click())`); await sleep(400); }
await sleep(1200);
const titles = await ev(`[...document.querySelectorAll('.continuous-section .section-title__text')].map(e=>e.textContent.trim()).join(' | ')`);
check('tag-order', titles.startsWith('All parts | Notes | Broken clip | Some app | What is a relay?'), titles);
await shot('scroll-top');
check('nothing-loaded-before-play', (await ev(`performance.getEntriesByType('resource').filter(r=>/8199/.test(r.name)).length`)) === 0);
await clickAt(await rectOf(`document.querySelector('.ec video')`)); 
await ev(`(async()=>{const v=document.querySelector('.ec video'); v.muted=true; try{await v.play()}catch(e){window.__pe=String(e)}})()`); await sleep(1500);
const vid = await ev(`(()=>{const v=document.querySelector('.ec video'); return JSON.stringify({t:v.currentTime,w:v.videoWidth,err:window.__pe,tracks:v.textTracks.length})})()`);
check('video-plays', JSON.parse(vid).w === 320 && JSON.parse(vid).t > 0, vid);
check('captions', JSON.parse(vid).tracks === 1);
await shot('video');
await ev(`[...document.querySelectorAll('.ec video')].at(-1).play().catch(()=>{})`); await sleep(1200);
check('broken-video-says-so', (await ev(`[...document.querySelectorAll('.ec__note')].some(e=>/didn't load/.test(e.textContent))`)) === true);
check('unknown-kind-card', (await ev(`(()=>{const t=[...document.querySelectorAll('.ec')].map(e=>e.textContent).join(' ');return /An app/.test(t)&&/kind 35130/.test(t)&&!/<html>/.test(t)})()`)) === true);
check('poll-options', /A server.*A race/.test(await ev(`document.querySelector('.ec__options')?.textContent ?? ''`)));

// nostr: link → in-app reference, no popup; web link → popup.
const ref = await ev(`(()=>{const b=[...document.querySelectorAll('.nd-ref')].find(b=>b.textContent==='the poll'); return b?!b.disabled:null})()`);
check('nostr-link-is-a-ref', ref === true, String(ref));
const web = `[...document.querySelectorAll('.section-content a[href]')].find(a=>/example/.test(a.href))`;
await clickJs(web); await sleep(400);
check('popup-asks', /This will take you to example\.com/.test(await ev(`document.querySelector('.lc-modal')?.textContent ?? ''`)));
await shot('popup');
await clickAt({ x: 8, y: 8 }); await sleep(300);
check('outside-click-cancels', (await count('.lc-modal')) === 0 && (await ev('window.__opened.length')) === 0);
await clickJs(web); await sleep(300);
await send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape' }); await sleep(300);
check('esc-cancels', (await count('.lc-modal')) === 0 && (await ev('window.__opened.length')) === 0 && (await count('.pane__body--reader')) > 0);
await clickJs(web); await sleep(300); await clickJs(byText('.lc-btn', /^Cancel/)); await sleep(300);
check('cancel-button', (await count('.lc-modal')) === 0 && (await ev('window.__opened.length')) === 0);
await clickJs(web); await sleep(300); await clickJs(byText('.lc-btn', /Open in browser/)); await sleep(300);
check('open-button', (await ev('window.__opened.join()')) === 'https://example.com/page' && (await count('.lc-modal')) === 0, await ev('window.__opened.join()'));
await clickJs(`[...document.querySelectorAll('.nd-ref')].find(b=>b.textContent==='the poll')`); await sleep(900);
check('ref-stays-in-app', (await ev('window.__opened.length')) === 1 && (await count('.lc-modal')) === 0);
await shot('after-ref');
ws.close();
const failed = results.filter((r) => !r.ok).length;
console.log(`\n${results.length - failed}/${results.length} passed · screenshots in ${OUT}`);
process.exit(failed ? 1 : 0);
