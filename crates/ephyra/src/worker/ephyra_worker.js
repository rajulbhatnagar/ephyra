// ephyra_worker.js: the Node side of ephyra::worker (WorkerSpec::node runs it with `node -e`). JSON lines on
// stdin: {"load":1} imports the module named by argv[1] (after ephyra started coverage), {"id","input",...} calls
// its function, {"cdp",...} goes to an in-process inspector session, so coverage needs no port. Replies on stdout.
'use strict';
const inspector = require('node:inspector');
if (inspector.url()) throw new Error(`the inspector listens at ${inspector.url()}; ephyra's Node worker opens no port`);
const out = process.stdout, say = out.write.bind(out), session = new inspector.Session();
out.write = process.stderr.write.bind(process.stderr); // console.log and stray writes go to stderr
session.connect();
const reply = o => say(JSON.stringify(o) + '\n'), text = f => { try { return String(f()); } catch { return '?'; } };
const fail = e => ({ exception: text(() => typeof e?.name === 'string' ? e.name : typeof e), message: text(() => e?.message ?? e) });
const json = v => JSON.stringify(v, (k, x) => { if (typeof x === 'number' && !isFinite(x)) throw new TypeError(`output is not JSON: ${x}`); return x; });
// With coverage on, coverage is taken in the turn a request starts and once its output is JSON; the driver's next
// Profiler.takePreciseCoverage gets the second, after the first with its counts zeroed (its functions
// join the table, its hits are no request's), so a timer firing between requests is no request's.
let run, covering = false, taken, before;
const take = () => new Promise(r => session.post('Profiler.takePreciseCoverage', (e, x) => r({ error: e ? String(e.message) : undefined, result: x?.result })));
const zero = scripts => scripts.filter(s => s.url.startsWith('file:') && !/[\\/]node_modules[\\/]/.test(s.url)).map(s => ({ ...s, functions: s.functions.map(f => ({ ...f, ranges: f.ranges.map(b => ({ ...b, count: 0 })) })) }));
require('node:readline').createInterface({ input: process.stdin }).on('close', () => process.exit(0)).on('line', async line => {
  const m = JSON.parse(line);
  if (m.cdp !== undefined && m.method === 'Profiler.takePreciseCoverage' && taken) { const t = taken; taken = undefined; return reply({ cdp: m.cdp, error: t.error, result: t.result && { result: t.result } }); }
  if (m.cdp !== undefined) return session.post(m.method, m.params, (e, r) => { covering ||= !e && m.method === 'Profiler.startPreciseCoverage'; reply({ cdp: m.cdp, error: e ? String(e.message) : undefined, result: r }); });
  if (m.load !== undefined) {
    const x = await import(require('node:url').pathToFileURL(require('node:path').resolve(process.argv[1])));
    const o = [x.default, x].find(o => typeof o?.handle === 'function'); // a `handle` method keeps its `this`
    run = typeof x.default === 'function' ? x.default : o && ((input, request) => o.handle(input, request));
    if (!run) throw new TypeError(`${process.argv[1]} exports no function (module.exports, default or handle)`);
    return reply({ load: true });
  }
  if (covering) before = await take();
  let output, body; try { output = await run(m.input, m); } catch (e) { output = fail(e); }
  try { body = json(output === undefined ? null : output) ?? json(fail(new TypeError(`output is not JSON: ${typeof output}`))); } catch (e) { body = json(fail(e)); }
  if (covering) { const after = await take(); taken = { error: before.error ?? after.error, result: after.result && before.result && [...zero(before.result), ...after.result] }; }
  say(`{"id":${JSON.stringify(m.id)},"output":${body}}\n`);
});
