// ephyra_worker.js: the Node side of ephyra::worker (WorkerSpec::node runs it with `node -e`). JSON lines on
// stdin: {"load":1} imports the module named by argv[1] (after ephyra started coverage), {"id","input",...} calls
// its function, {"cdp",...} goes to an in-process inspector session, so coverage needs no port. Replies on stdout.
'use strict';
const out = process.stdout, say = out.write.bind(out), session = new (require('node:inspector').Session)();
out.write = process.stderr.write.bind(process.stderr); // console.log and stray writes go to stderr
session.connect();
const reply = o => say(JSON.stringify(o) + '\n'), fail = e => ({ exception: e?.name ?? typeof e, message: String(e?.message ?? e) });
let run;
require('node:readline').createInterface({ input: process.stdin }).on('close', () => process.exit(0)).on('line', async line => {
  const m = JSON.parse(line);
  if (m.cdp !== undefined) return session.post(m.method, m.params, (e, r) => reply({ cdp: m.cdp, error: e ? String(e.message) : undefined, result: r }));
  if (m.load !== undefined) {
    const x = await import(require('node:url').pathToFileURL(require('node:path').resolve(process.argv[1])));
    run = [x.default, x.default?.handle, x.handle].find(f => typeof f === 'function');
    if (!run) throw new TypeError(`${process.argv[1]} exports no function (module.exports, default or handle)`);
    return reply({ load: true });
  }
  let output; try { output = await run(m.input, m); } catch (e) { output = fail(e); }
  try { reply({ id: m.id, output: output === undefined ? null : output }); } catch (e) { reply({ id: m.id, output: fail(e) }); }
});
