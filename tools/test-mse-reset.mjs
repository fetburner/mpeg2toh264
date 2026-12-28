import assert from "node:assert/strict";
import { unlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

import { build } from "esbuild";

class FakeSourceBuffer extends EventTarget {
  mode = "segments";
  updating = false;
  appended = [];
  removed = [];
  buffered = {
    length: 0,
    start: () => 0,
    end: () => 0,
  };

  appendBuffer(data) {
    assert.equal(this.updating, false);
    this.updating = true;
    this.appended.push(data);
  }

  remove(start, end) {
    assert.equal(this.updating, false);
    this.updating = true;
    this.removed.push([start, end]);
  }

  complete() {
    assert.equal(this.updating, true);
    this.updating = false;
    this.dispatchEvent(new Event("updateend"));
  }

  changeType() {}
}

class FakeMediaSource extends EventTarget {
  static isTypeSupported() {
    return true;
  }

  readyState = "open";
  duration = Number.NaN;
  sourceBuffers = [];
  ended = 0;

  constructor() {
    super();
    queueMicrotask(() => this.dispatchEvent(new Event("sourceopen")));
  }

  addSourceBuffer() {
    const sourceBuffer = new FakeSourceBuffer();
    this.sourceBuffers.push(sourceBuffer);
    return sourceBuffer;
  }

  endOfStream() {
    this.ended++;
  }
}

const output = join(tmpdir(), `mpeg2toh264-mse-test-${process.pid}.mjs`);
globalThis.MediaSource = FakeMediaSource;

try {
  await build({
    entryPoints: ["packages/player/src/mse.ts"],
    outfile: output,
    bundle: true,
    format: "esm",
    platform: "browser",
  });
  const { MseSink } = await import(pathToFileURL(output));
  const options = {
    queueHighWaterMark: 1024 * 1024,
    maxAheadSeconds: 8,
    keepBehindSeconds: 10,
    seek() {},
  };
  const bytes = (value) => new Uint8Array([value]).buffer;
  const picture = (value) => ({
    mimeCodec: "video/mp4; codecs=avc1.640028",
    data: bytes(value),
  });
  const sound = (value) => ({
    mimeCodec: "audio/mp4; codecs=mp4a.40.2",
    data: bytes(value),
  });
  const appended = (sourceBuffer) =>
    sourceBuffer.appended.map((data) => new Uint8Array(data)[0]);
  const settle = (...sourceBuffers) => {
    while (sourceBuffers.some((sourceBuffer) => sourceBuffer.updating))
      for (const sourceBuffer of sourceBuffers)
        if (sourceBuffer.updating) sourceBuffer.complete();
  };

  // A reset empties each buffer before anything of the new stretch goes in,
  // even with an append of the old one still under way.
  {
    const sink = new MseSink(options);
    await sink.open(picture(1), sound(2));
    const [video, audio] = sink.mediaSource.sourceBuffers;
    sink.push(bytes(3), bytes(4), 0, true);
    sink.reset();
    await sink.open(picture(5), sound(6));
    sink.push(bytes(7), bytes(8), 10, true);
    settle(video, audio);
    for (const sourceBuffer of [video, audio])
      assert.deepEqual(sourceBuffer.removed, [[0, Number.POSITIVE_INFINITY]]);
    assert.deepEqual(appended(video), [1, 5, 7]);
    assert.deepEqual(appended(audio), [2, 6, 8]);
  }

  // Other sound goes in behind the sound already on its way, so that it takes
  // the place of that too, and the picture's buffer has no part in it. Appending
  // opens a stream that was ended, so it can be ended again.
  {
    let replaced = 0;
    const sink = new MseSink({ ...options, onSoundReplaced: () => replaced++ });
    await sink.open(picture(1), sound(2));
    const [video, audio] = sink.mediaSource.sourceBuffers;
    sink.push(bytes(3), bytes(4), 0, true);
    sink.replaceSound([
      { init: sound(5), data: bytes(6) },
      { init: null, data: bytes(7) },
    ]);
    const finished = sink.finish();
    // Said once, when the last of it is in and not before.
    for (let count = 0; count < 4; count++) audio.complete();
    assert.deepEqual(appended(audio), [2, 4, 5, 6, 7]);
    assert.equal(replaced, 0);
    settle(video, audio);
    await finished;
    assert.equal(replaced, 1);
    assert.deepEqual(appended(video), [1, 3]);
    assert.deepEqual(appended(audio), [2, 4, 5, 6, 7]);
    assert.equal(sink.mediaSource.ended, 1);
    sink.replaceSound([{ init: null, data: bytes(8) }]);
    const again = sink.finish();
    assert.equal(sink.mediaSource.ended, 1);
    settle(audio);
    await again;
    assert.equal(sink.mediaSource.ended, 2);
  }

  // A duration waits for both buffers to be idle at once, which two queues
  // taking turns would never be on their own.
  {
    const sink = new MseSink(options);
    await sink.open(picture(1), sound(2));
    const [video, audio] = sink.mediaSource.sourceBuffers;
    for (let count = 0; count < 4; count++)
      sink.push(bytes(3), bytes(4), count, true);
    sink.setDuration(60);
    video.complete();
    assert.equal(video.updating, false);
    assert.ok(Number.isNaN(sink.mediaSource.duration));
    audio.complete();
    assert.equal(sink.mediaSource.duration, 60);
    assert.ok(video.updating && audio.updating);
  }

  // A stream with no sound in it has one buffer.
  {
    const sink = new MseSink(options);
    await sink.open(picture(1), null);
    sink.push(bytes(3), null, 0, true);
    const { sourceBuffers } = sink.mediaSource;
    settle(...sourceBuffers);
    assert.deepEqual(sourceBuffers.map(appended), [[1, 3]]);
  }
} finally {
  delete globalThis.MediaSource;
  await unlink(output).catch(() => {});
}
