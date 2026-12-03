import assert from "node:assert/strict";
import fs from "node:fs";
import ts from "typescript";
import { createServer } from "vite";

// Execute the production read loop, not a duplicate of the EOF decision.
// Only transport/queue notifications are simulated; conversion is outside
// this test and remains covered by the transcoder and MSE suites.
const source = fs.readFileSync("packages/player/src/worker.ts", "utf8");
const tree = ts.createSourceFile(
  "worker.ts",
  source,
  ts.ScriptTarget.Latest,
  true,
);
const readings = [];
const reopens = [];
function visit(node) {
  if (ts.isVariableDeclaration(node) && node.name.getText(tree) === "reading")
    readings.push(node.initializer.getText(tree));
  if (ts.isMethodDeclaration(node) && node.name.getText(tree) === "#reopen")
    reopens.push(node.getText(tree));
  ts.forEachChild(node, visit);
}
visit(tree);
assert.equal(readings.length, 1, "production reading loop must be unambiguous");
assert.equal(reopens.length, 1, "production reopen must be unambiguous");
const [reading] = readings;
const [reopenMethod] = reopens;
const server = await createServer({
  server: { middlewareMode: true },
  optimizeDeps: { noDiscovery: true, include: [] },
});
try {
  const { isRangeExhaustion, isRangeNotSatisfiable, withRangeContext } =
    await server.ssrLoadModule("/packages/player/src/source.ts");
  const js = ts.transpileModule(
    `let openSource;
  class Reader {
    #command = {url: "test", id: 1};
    #leg = {signal: {aborted:false}};
    #totalBytes; #readingMs = 0; #follow = false;
    #running() {return !this.#leg.signal.aborted;}
    #grow() {}
    ${reopenMethod}
    constructor(total) {this.#totalBytes = total;}
    setFollow(follow) {this.#follow = follow;}
    async run(source, reopen, abort) {
      const leg=1, id=1, chunks=[];
      const available={set(){}, abandon(){}}, refill={set(){}, async wait(){}, abandon(){}};
      let queuedBytes=0, nextByte=source.offset, response=source;
      let ended=false, readError=null, firstRead=true;
      openSource=async()=>{if(abort)this.#leg.signal.aborted=true; return reopen();};
      const reading=${reading};
      await reading;
      return {ended, readError, chunks:chunks.length, nextByte};
    }
  }`,
    { compilerOptions: { target: ts.ScriptTarget.ES2022 } },
  ).outputText;
  const Reader = new Function(
    "isRangeExhaustion",
    "isRangeNotSatisfiable",
    "withRangeContext",
    "INPUT_QUEUE_HIGH_WATER_BYTES",
    "MAX_TRANSCODE_CHUNK_BYTES",
    "FOLLOW_POLL_MS",
    "sleep",
    "post",
    "mark",
    `${js}; return Reader;`,
  )(
    isRangeExhaustion,
    isRangeNotSatisfiable,
    withRangeContext,
    1,
    10,
    0,
    async () => {},
    () => {},
    () => {},
  );
  const error416 = () => new Error("range refused", { cause: { status: 416 } });
  function sourceWith(read) {
    return {
      offset: 0,
      resumable: true,
      close() {},
      stream: {
        getReader() {
          return { read };
        },
      },
    };
  }
  const chunk = () =>
    sourceWith(async () => ({ value: new Uint8Array([1, 2]), done: false }));
  const refused = async () => {
    throw error416();
  };
  let r = await new Reader(2).run(chunk(), refused, false);
  assert.equal(r.readError, null);
  assert.equal(r.chunks, 1);
  assert.equal(r.ended, true);
  for (const total of [null, 3]) {
    r = await new Reader(total).run(chunk(), refused, false);
    assert.ok(r.readError instanceof Error);
  }
  r = await new Reader(2).run(
    chunk(),
    async () => {
      throw new Error("network failed");
    },
    false,
  );
  assert.ok(r.readError instanceof Error);
  // A reader rejection with a synthetic 416 cause must not be treated as a
  // refused reopen, even when the known end has already been reached.
  r = await new Reader(0).run(sourceWith(refused), refused, false);
  assert.ok(r.readError instanceof Error);
  r = await new Reader(2).run(chunk(), refused, true);
  assert.equal(r.readError, null); // cancellation is owned by the enclosing leg
  r = await new Reader(null).run(
    sourceWith(async () => ({ done: true })),
    async () => assert.fail("normal EOF must not reopen"),
    false,
  );
  assert.equal(r.readError, null);
  assert.equal(r.ended, true);
  assert.equal(r.chunks, 0);
  // Following a file still being written, the end of a response and a 416
  // both mean the writer has not got there yet: reading goes on from the next
  // byte once the file grows, and ends at the last byte once following stops.
  let reader = new Reader(null);
  reader.setFollow(true);
  const steps = [
    refused,
    async () => chunk(),
    async () => {
      reader.setFollow(false);
      throw error416();
    },
    refused,
  ];
  let opens = 0;
  r = await reader.run(
    sourceWith(async () => ({ done: true })),
    () => steps[opens++](),
    false,
  );
  assert.equal(r.readError, null);
  assert.equal(r.ended, true);
  assert.equal(r.chunks, 1);
  assert.equal(r.nextByte, 2);
  assert.equal(opens, 4);
  // Following waits out only a 416; any other failure still stops the load.
  // Were it waited out too, following stops at the third try so that the
  // case ends instead of retrying for ever.
  reader = new Reader(null);
  reader.setFollow(true);
  opens = 0;
  r = await reader.run(
    sourceWith(async () => ({ done: true })),
    async () => {
      if (++opens === 3) reader.setFollow(false);
      throw new Error("network failed");
    },
    false,
  );
  assert.ok(r.readError instanceof Error);
  assert.equal(opens, 1);
  console.log("production range reading: 9 cases passed");
} finally {
  await server.close();
}
