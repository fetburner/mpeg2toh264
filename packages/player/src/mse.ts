/**
 * Feeding Media Source Extensions, from wherever the `MediaSource` lives.
 *
 * This module compiles into both programs: on the page it uses the DOM's MSE
 * declarations, in the worker the ones in worker-mse.d.ts. Nothing here
 * touches a media element -- the two things that need one, moving the playhead
 * and reading it, go through `seek` and `setCurrentTime` -- so the same buffer
 * management runs whether MSE is on the page or in the worker.
 */
import {
  QUEUE_HIGH_WATER_FRAGMENTS,
  type Opening,
  type SoundReplacement,
} from "./protocol.js";

/**
 * How far short of a restart point a removal stops, in seconds.
 *
 * `remove` takes seconds as a double and the browser rounds them into its own
 * time base, so asking it to stop exactly on a frame is asking it to agree
 * about the last bit of a repeating fraction. It does not always: 68540 ticks
 * of 90 kHz is 0.7615555555555555 either way round, and one unit in the last
 * place on the wrong side puts that frame inside the range. That frame is the
 * random access point, and removing one takes everything after it as well, as
 * far as the *next* random access point -- twelve seconds of media, gone,
 * including whatever was about to be shown.
 *
 * Stopping a little short leaves the point safely outside. It has to be less
 * than one frame, or the frame before the point survives instead, and being no
 * random access point itself it carries the removal onward just the same.
 */
const REMOVE_MARGIN_SECONDS = 0.001;

/** Whatever this browser calls the thing a `SourceBuffer` is appended to. */
type MediaSourceConstructor = {
  new (): MediaSource;
  isTypeSupported(type: string): boolean;
  /**
   * Whether a worker may own one. Optional because the managed one is reached
   * through `globalThis`, where nothing guarantees it answers at all.
   */
  readonly canConstructInDedicatedWorker?: boolean;
};

/**
 * Managed Media Source, where there is one.
 *
 * An iPhone has no `MediaSource` at all -- Safari gives iOS this instead, and
 * a page that only knows the older name plays nothing there. It is the same
 * API with the user agent in charge of the buffer: it says through
 * `startstreaming` and `endstreaming` when it wants data and when it has
 * enough, and it may hand memory back on its own rather than waiting to be
 * asked. Both are things a producer should listen to, which is what `#streaming`
 * below is for.
 *
 * Reached through `globalThis` because neither lib.dom.d.ts nor
 * lib.webworker.d.ts declares it (checked against TypeScript 5.9), and typed
 * as its unmanaged twin because everything used here is common to the two.
 */
const managedMediaSource = (
  globalThis as { ManagedMediaSource?: MediaSourceConstructor }
).ManagedMediaSource;

/**
 * Which of the two to open, given whether the managed one is preferred.
 *
 * Where a browser has both -- Safari on a Mac or an iPad -- the plain one is
 * taken by default: it is the one whose eviction this file was written
 * against, and the buffer stays the page's own business. `preferManaged`
 * asks for the other, which is worth doing to see on a desktop what an iPhone
 * will do. Null where the browser has neither.
 */
function mediaSourceClass(
  preferManaged = false,
): MediaSourceConstructor | null {
  const plain: MediaSourceConstructor | null =
    typeof MediaSource === "undefined" ? null : MediaSource;
  if (preferManaged && managedMediaSource) return managedMediaSource;
  return plain ?? managedMediaSource ?? null;
}

/**
 * Whether Media Source Extensions here will take this codec.
 *
 * Asking the constructor that would be opened rather than `MediaSource`, which
 * on an iPhone is not there to be asked.
 */
export function mediaSourceSupports(mimeCodec: string, preferManaged = false) {
  return mediaSourceClass(preferManaged)?.isTypeSupported(mimeCodec) ?? false;
}

/**
 * Whether a worker may own the one that would be opened.
 *
 * The two answer for themselves: MSE in Workers is Chromium's, and Chromium
 * has no managed source, so the managed answer is no everywhere today. It is
 * asked rather than assumed because the exposure is the specification's to
 * widen, not this player's to decide.
 */
export function mediaSourceConstructsInWorker(preferManaged = false): boolean {
  return (
    mediaSourceClass(preferManaged)?.canConstructInDedicatedWorker === true
  );
}

/** Whether this browser has a Managed Media Source to open at all. */
export function supportsManagedMediaSource(): boolean {
  return managedMediaSource !== undefined;
}

/**
 * Whether the managed one is all there is, as it is on an iPhone. A player
 * there opens one whatever it was asked for, which is worth showing a viewer
 * who is being offered the choice.
 */
export function requiresManagedMediaSource(): boolean {
  return typeof MediaSource === "undefined" && managedMediaSource !== undefined;
}

/** Where a producer hands fragments, and how it learns to slow down. */
export interface FragmentSink {
  /** Resolves once there is room for more fragments. */
  ready(): Promise<void>;
  /** Take the initialization segments and open the stream for them. */
  open(picture: Opening, sound: Opening | null): Promise<void>;
  /** Either is null where the fragment has none of it. */
  push(
    picture: ArrayBuffer | null,
    sound: ArrayBuffer | null,
    start: number,
    randomAccess: boolean,
  ): void;
  /**
   * Put these where the sound at the same times is, whether it has been
   * appended or is still on its way.
   */
  replaceSound(segments: SoundReplacement[]): void;
  /**
   * Throw away everything buffered and everything queued, and expect the
   * fragments after this to belong somewhere else on the timeline.
   */
  reset(): void;
  /** No more fragments: drain what is queued and end the stream. */
  finish(): Promise<void>;
  /** Give up, releasing anyone waiting on `ready` or `finish`. */
  close(): void;
}

/** A latch a producer can await, so backpressure costs no polling. */
export class ReadyGate {
  #open = true;
  #waiting: (() => void)[] = [];

  get open(): boolean {
    return this.#open;
  }

  /** Returns whether this changed anything. */
  set(open: boolean): boolean {
    if (open === this.#open) return false;
    this.#open = open;
    if (open) this.#release();
    return true;
  }

  wait(): Promise<void> {
    if (this.#open) return Promise.resolve();
    return new Promise((resolve) => {
      this.#waiting.push(resolve);
    });
  }

  /** Let everyone through whatever the state is, for teardown. */
  abandon(): void {
    this.#release();
  }

  #release(): void {
    const waiting = this.#waiting;
    this.#waiting = [];
    for (const resolve of waiting) resolve();
  }
}

export interface MseSinkOptions {
  /**
   * Open a Managed Media Source where the browser has both. An iPhone has only
   * the managed one and gets it either way. See `mediaSourceClass`.
   */
  preferManaged?: boolean;
  /** Stop taking fragments above this many bytes waiting to be appended. */
  queueHighWaterMark: number;
  /** Stop taking fragments while the buffer reaches this far past the playhead. */
  maxAheadSeconds: number;
  /** Seconds of played media to keep behind the playhead when evicting. */
  keepBehindSeconds: number;
  /** Move the playhead, which only whoever holds the media element can do. */
  seek(time: number): void;
  /** The sound given to `replaceSound` is in the buffer, all of it. */
  onSoundReplaced?(): void;
  /** Whether there is room for more fragments. */
  onReadyChange?(ready: boolean): void;
  /** Whether the media buffer is full and conversion has to wait. */
  onBlocked?(blocked: boolean): void;
  /**
   * A step worth timing: `sourceopen` when the media element has taken the
   * MediaSource, and `appended` when the first media segment is in the buffer.
   * The two bracket everything MSE does before playback can begin.
   */
  onMark?(name: "sourceopen" | "appended"): void;
  onError?(error: Error): void;
}

interface Pending {
  data: ArrayBuffer;
  /**
   * What an initialization segment is for, which the `SourceBuffer` is changed
   * to if it is not what it was opened with. Null for media: an initialization
   * segment buffers none, so it places no playhead.
   */
  mimeCodec: string | null;
  /** Whether this is the last of the sound one `replaceSound` was given. */
  replaced?: boolean;
}

type Operation =
  // An updateend belongs to the entry and timeline that started it. A reset
  // may replace the queue before the browser finishes the old append.
  | { type: "append"; pending: Pending; epoch: number }
  | { type: "remove" | "clear" };

/** One `SourceBuffer`, and what is waiting to be done to it. */
class Track {
  operation: Operation | null = null;
  queue: Pending[] = [];
  /** Whether the browser last refused an append for want of room. */
  full = false;
  /** Whether everything buffered is waiting to be thrown away; see `reset`. */
  clearing = false;
  /** Up to where what is buffered is waiting to be; see MseSink#evict. */
  removeEnd: number | null = null;

  constructor(
    readonly sourceBuffer: SourceBuffer,
    /** What the `SourceBuffer` was opened with, or last changed to. */
    public mimeCodec: string,
  ) {}

  get busy(): boolean {
    return this.operation !== null || this.sourceBuffer.updating;
  }
}

/**
 * The picture and the sound each go into a `SourceBuffer` of their own.
 *
 * One that holds both takes what is appended to it as a single run of the
 * timeline, so laying other sound over what is buffered would go back over the
 * picture too: Chrome removes what it held of that from there on, and playback
 * stands still until the conversion catches up. In a buffer of its own the
 * sound can be replaced a frame at a time with the picture playing on.
 */
export class MseSink implements FragmentSink {
  /**
   * Made in the constructor rather than in `open`, because a caller needs
   * something to attach before the codec is known: the worker sends
   * `mediaSource.handle` across the moment a load starts, and `sourceopen`
   * does not fire until the page has put it on the element -- long before the
   * first init fragment.
   */
  readonly mediaSource: MediaSource;

  /**
   * Whether that is a Managed Media Source, which a media element takes in its
   * own way. See the player's `#createSink`.
   */
  readonly managed: boolean;

  /** The one the source was made from, and the one that answers for codecs. */
  readonly #class: MediaSourceConstructor;
  readonly #options: MseSinkOptions;
  readonly #opened: Promise<void>;
  #picture: Track | null = null;
  #sound: Track | null = null;
  /**
   * Whether a managed source wants data at the moment.
   *
   * True until told otherwise, and always true for an unmanaged source, which
   * takes whatever it is given. A managed one starts out not streaming and
   * asks once it is attached and playing, so waiting for permission before the
   * initialization segment would mean waiting for a player that never starts:
   * this holds the door open until `endstreaming` closes it.
   */
  #streaming = true;
  /** The last thing said about there being no room, so it is said once. */
  #blocked = false;
  /** Which stretch of timeline is being filled. Bumped by every `reset`. */
  #epoch = 0;
  /** A duration to put on the MediaSource as soon as it will take one. */
  #pendingDuration: number | null = null;
  /** Media times a decoder can start from, in order; see #evict. */
  #randomAccessPoints: number[] = [];
  /** Whether the playhead has been put where the media starts; see #startAtMedia. */
  #playheadPlaced = false;
  #currentTime = 0;
  #closed = false;
  #ending = false;
  readonly #room = new ReadyGate();
  #drained: (() => void)[] = [];

  constructor(options: MseSinkOptions) {
    this.#options = options;
    const source = mediaSourceClass(options.preferManaged);
    if (!source) throw new Error("this browser has no Media Source Extensions");
    this.#class = source;
    this.mediaSource = new source();
    this.managed = source === managedMediaSource;
    if (this.managed) {
      this.mediaSource.addEventListener(
        "startstreaming",
        this.#onStartStreaming,
      );
      this.mediaSource.addEventListener("endstreaming", this.#onEndStreaming);
    }
    this.#opened = new Promise((resolve) => {
      this.mediaSource.addEventListener(
        "sourceopen",
        () => {
          options.onMark?.("sourceopen");
          resolve();
        },
        { once: true },
      );
    });
  }

  ready(): Promise<void> {
    return this.#room.wait();
  }

  /**
   * Open the stream, or -- for the initialization segment a seek brings with
   * it -- re-open the one already running.
   */
  async open(picture: Opening, sound: Opening | null): Promise<void> {
    for (const opening of sound ? [picture, sound] : [picture]) {
      if (!this.#class.isTypeSupported(opening.mimeCodec))
        throw new Error(`unsupported codec: ${opening.mimeCodec}`);
    }
    await this.#opened;
    if (this.#closed) return;
    // Both before anything is appended to either: a MediaSource takes no more
    // of them once it knows what it is playing.
    this.#picture ??= this.#addTrack(picture.mimeCodec);
    if (sound) this.#sound ??= this.#addTrack(sound.mimeCodec);
    this.#picture.queue.push(picture);
    if (sound) this.#sound!.queue.push(sound);
    this.#applyDuration();
    this.#advance();
  }

  push(
    picture: ArrayBuffer | null,
    sound: ArrayBuffer | null,
    start: number,
    randomAccess: boolean,
  ): void {
    if (this.#closed) return;
    if (randomAccess) this.#randomAccessPoints.push(start);
    if (picture) this.#picture?.queue.push({ data: picture, mimeCodec: null });
    if (sound) this.#sound?.queue.push({ data: sound, mimeCodec: null });
    this.#advance();
  }

  replaceSound(segments: SoundReplacement[]): void {
    if (this.#closed || !this.#sound) return;
    segments.forEach(({ init, data }, index) => {
      if (init) this.#sound?.queue.push(init);
      this.#sound?.queue.push({
        data,
        mimeCodec: null,
        replaced: index === segments.length - 1,
      });
    });
    this.#advance();
  }

  #addTrack(mimeCodec: string): Track {
    const sourceBuffer = this.mediaSource.addSourceBuffer(mimeCodec);
    sourceBuffer.mode = "segments";
    const track = new Track(sourceBuffer, mimeCodec);
    sourceBuffer.addEventListener("updateend", () => this.#onUpdateEnd(track));
    sourceBuffer.addEventListener("error", this.#onSourceBufferError);
    return track;
  }

  get #tracks(): Track[] {
    return [this.#picture, this.#sound].filter((track) => track !== null);
  }

  /**
   * How long the whole presentation is.
   *
   * Without this the media element has no timeline to offer a viewer: it is
   * what turns `seekable` into the length of the file rather than the length
   * of what has been converted so far.
   */
  setDuration(seconds: number): void {
    this.#pendingDuration = seconds;
    this.#applyDuration();
  }

  /**
   * Throw away everything buffered and everything queued.
   *
   * A seek lands somewhere the buffer does not reach, and what follows it is
   * a different part of the file: keeping the old media would leave the
   * timeline with a hole in the middle and the eviction bookkeeping describing
   * bytes that are no longer there.
   */
  reset(): void {
    if (this.#closed) return;
    this.#epoch++;
    this.#randomAccessPoints = [];
    this.#playheadPlaced = false;
    this.#ending = false;
    for (const track of this.#tracks) {
      track.queue = [];
      track.full = false;
      track.removeEnd = null;
      track.clearing = true;
    }
    this.#updateBlocked();
    // Whoever was waiting on the drain is waiting for a stream that is not
    // being ended after all.
    this.#settleDrain(true);
    this.#advance();
  }

  async finish(): Promise<void> {
    this.#ending = true;
    // Nothing was ever opened, so there is nothing to drain and no stream to
    // end -- an input we could make no track out of takes this path.
    if (this.#closed || !this.#picture) return;
    const epoch = this.#epoch;
    await new Promise<void>((resolve) => {
      this.#drained.push(resolve);
      this.#advance();
    });
    // A seek during the drain releases this without the queue having emptied,
    // and what follows is a stream that is not ending after all.
    if (this.#closed || this.#epoch !== epoch) return;
    if (this.mediaSource.readyState === "open") this.mediaSource.endOfStream();
  }

  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    if (this.managed) {
      this.mediaSource.removeEventListener(
        "startstreaming",
        this.#onStartStreaming,
      );
      this.mediaSource.removeEventListener(
        "endstreaming",
        this.#onEndStreaming,
      );
    }
    this.#picture = null;
    this.#sound = null;
    this.#randomAccessPoints = [];
    this.#room.abandon();
    this.#settleDrain(true);
  }

  /** Tell the sink where playback has got to, so it can evict what is behind. */
  setCurrentTime(time: number): void {
    this.#currentTime = time;
    this.#evict();
    this.#advance();
  }

  /** Start whatever can be started, and say whether there is room for more. */
  #advance(): void {
    this.#updateRoom();
    for (const track of this.#tracks) this.#pump(track);
    this.#settleDrain(false);
  }

  #pump(track: Track): void {
    if (this.#closed || track.busy) return;
    // A duration can only be put on while neither buffer is at work, and with
    // two of them there would always be one. So nothing new is started while
    // one waits.
    if (this.#pendingDuration !== null && this.#takesDuration()) {
      this.#applyDuration();
      if (this.#pendingDuration !== null) return;
    }
    const { sourceBuffer } = track;
    // Emptying the buffer comes before anything queued behind it, and settles
    // the quota on its own.
    if (track.clearing) {
      track.operation = { type: "clear" };
      try {
        sourceBuffer.remove(0, Number.POSITIVE_INFINITY);
      } catch (error) {
        track.operation = null;
        track.clearing = false;
        this.#fail(error);
      }
      return;
    }
    if (track.removeEnd !== null) {
      const end = track.removeEnd;
      track.removeEnd = null;
      track.operation = { type: "remove" };
      sourceBuffer.remove(0, end);
      return;
    }
    if (track.full) return;
    const next = track.queue[0];
    if (!next) return;
    if (next.mimeCodec !== null && next.mimeCodec !== track.mimeCodec) {
      // Resuming elsewhere in the same file can turn up a different profile,
      // and only changeType lets a SourceBuffer accept one. It cannot run
      // while an append is in flight, so it waits for the segment it belongs
      // to.
      try {
        sourceBuffer.changeType(next.mimeCodec);
        track.mimeCodec = next.mimeCodec;
      } catch (error) {
        this.#fail(error);
        return;
      }
    }
    track.operation = { type: "append", pending: next, epoch: this.#epoch };
    try {
      sourceBuffer.appendBuffer(next.data);
    } catch (error) {
      track.operation = null;
      if (
        error instanceof DOMException &&
        error.name === "QuotaExceededError"
      ) {
        track.full = true;
        this.#updateRoom();
        this.#updateBlocked();
        // Try at once rather than waiting for playback to raise an event: if
        // the buffer ahead runs out first, nothing will raise one.
        this.#evict();
      } else this.#fail(error);
    }
  }

  #onUpdateEnd(track: Track): void {
    if (this.#closed) return;
    const { operation } = track;
    track.operation = null;
    if (operation?.type === "append") {
      if (
        operation.epoch === this.#epoch &&
        track.queue[0] === operation.pending
      ) {
        track.queue.shift();
        if (operation.pending.mimeCodec === null) this.#startAtMedia();
        if (operation.pending.replaced) this.#options.onSoundReplaced?.();
      }
    } else if (operation?.type === "remove") {
      track.full = false;
      this.#updateBlocked();
    } else if (operation?.type === "clear") {
      track.clearing = false;
    }
    this.#applyDuration();
    this.#evict();
    this.#advance();
  }

  /**
   * The managed source asking for data again, which is the only thing that
   * reopens the door `endstreaming` closed.
   */
  #onStartStreaming = (): void => {
    this.#streaming = true;
    this.#updateRoom();
    this.#updateBlocked();
  };

  /**
   * The managed source saying it has enough.
   *
   * What is already queued still goes in -- it was converted, and a few
   * fragments are cheaper to append than to convert again -- but nothing more
   * is taken until it asks. This is the whole point of the managed source: it
   * knows what the radio and the battery are doing and the page does not.
   */
  #onEndStreaming = (): void => {
    this.#streaming = false;
    this.#updateRoom();
    this.#updateBlocked();
  };

  #onSourceBufferError = (): void => {
    if (this.#closed) return;
    this.#fail(new Error("the SourceBuffer rejected what was appended"));
  };

  /**
   * Put the playhead where the media begins, which is not zero.
   *
   * The timeline keeps the distance the transport stream put between the two
   * tracks, so it opens with only the earlier one on it -- audio alone for over
   * 0.7 s where a recording starts mid-GOP, and at least one frame even when
   * they start together, because the muxer needs somewhere to put the first
   * decode time. buffered is the intersection of the two track buffers, so it
   * begins after that, and nothing is ever appended at zero. Chrome moves the
   * playhead into the first buffered range by itself; Firefox waits at zero for
   * data that is not coming.
   */
  #startAtMedia(): void {
    const start = this.#buffered()?.start;
    if (this.#playheadPlaced || start === undefined) return;
    this.#playheadPlaced = true;
    this.#options.onMark?.("appended");
    this.#options.seek(start);
  }

  /** The ends of what is there of every track, as the media element has it. */
  #buffered(): { start: number; end: number } | null {
    let start = 0;
    let end = Number.POSITIVE_INFINITY;
    for (const { sourceBuffer } of this.#tracks) {
      const { buffered } = sourceBuffer;
      if (buffered.length === 0) return null;
      start = Math.max(start, buffered.start(0));
      end = Math.min(end, buffered.end(buffered.length - 1));
    }
    return start < end && end < Number.POSITIVE_INFINITY
      ? { start, end }
      : null;
  }

  /**
   * Put the length of the file on the MediaSource, once it will take one.
   *
   * The setter only exists while the stream is open and nothing is updating,
   * so this runs again after every operation until it finds its moment. A
   * duration shorter than what is already buffered would evict the difference,
   * so what is buffered wins: it is the file speaking for itself.
   */
  #applyDuration(): void {
    const duration = this.#pendingDuration;
    if (duration === null || !this.#takesDuration()) return;
    if (this.#tracks.some((track) => track.busy)) return;
    let end = 0;
    for (const { sourceBuffer } of this.#tracks) {
      const { buffered } = sourceBuffer;
      if (buffered.length > 0)
        end = Math.max(end, buffered.end(buffered.length - 1));
    }
    this.#pendingDuration = null;
    try {
      this.mediaSource.duration = Math.max(duration, end);
    } catch (error) {
      this.#fail(error);
    }
  }

  #takesDuration(): boolean {
    return !this.#closed && this.mediaSource.readyState === "open";
  }

  /**
   * Drop what is behind the playhead, once a browser has said it is out of
   * room.
   *
   * Only some of them say so. Chrome and Safari throw `QuotaExceededError` and
   * hand the decision back; Firefox keeps its own ceiling and evicts by itself,
   * from its own bookkeeping, and does not need help. Removing anyway would
   * only be another chance to remove the wrong thing.
   */
  #evict(): void {
    const tracks = this.#tracks;
    if (!tracks.some((track) => track.full)) return;
    // Room is already being made, or everything is about to go.
    if (
      tracks.some(
        (track) =>
          track.clearing ||
          track.removeEnd !== null ||
          track.operation?.type === "remove",
      )
    )
      return;
    // Removing a range takes the frames after it as well, up to the next random
    // access point, so that nothing is left behind depending on what went away.
    // Restart points here are several times further apart than the margin kept
    // behind the playhead, so ending a removal at currentTime - keepBehind
    // regularly reaches past the playhead and deletes the frames about to be
    // shown -- playback then stalls until the viewer seeks over the hole. So a
    // removal ends just short of a restart point, and the frames after it
    // depend on nothing that went.
    const limit = this.#currentTime - this.#options.keepBehindSeconds;
    let stopAt = 0;
    for (const at of this.#randomAccessPoints) {
      if (at > limit) break;
      stopAt = at;
    }
    const removeEnd = stopAt - REMOVE_MARGIN_SECONDS;
    if (removeEnd <= 0) return;
    while (
      this.#randomAccessPoints.length > 0 &&
      this.#randomAccessPoints[0]! < stopAt
    ) {
      this.#randomAccessPoints.shift();
    }
    // The sound goes with the picture it was heard with, whichever of them ran
    // out of room.
    for (const track of tracks) {
      track.removeEnd = removeEnd;
      this.#pump(track);
    }
  }

  /** How far past the playhead the buffer reaches, in seconds. */
  #ahead(): number {
    const end = this.#buffered()?.end;
    return end === undefined ? 0 : end - this.#currentTime;
  }

  #updateRoom(): void {
    const tracks = this.#tracks;
    const queuedBytes = tracks
      .flatMap((track) => track.queue)
      .reduce((total, { data }) => total + data.byteLength, 0);
    const room =
      !tracks.some((track) => track.full) &&
      this.#streaming &&
      this.#ahead() < this.#options.maxAheadSeconds &&
      queuedBytes < this.#options.queueHighWaterMark &&
      tracks.every((track) => track.queue.length < QUEUE_HIGH_WATER_FRAGMENTS);
    if (this.#room.set(room)) this.#options.onReadyChange?.(room);
  }

  /**
   * Say whether conversion is waiting on the buffer, whichever of the two
   * reasons it is: no room left, or a managed source that wants nothing for
   * now. Both look the same from where the conversion sits.
   */
  #updateBlocked(): void {
    const blocked =
      this.#tracks.some((track) => track.full) || !this.#streaming;
    if (blocked === this.#blocked) return;
    this.#blocked = blocked;
    this.#options.onBlocked?.(blocked);
  }

  /** Wake `finish`, either because everything is appended or because we gave up. */
  #settleDrain(force: boolean): void {
    if (!force) {
      if (!this.#ending) return;
      if (this.#tracks.some((track) => track.queue.length > 0 || track.busy))
        return;
    }
    const waiting = this.#drained;
    this.#drained = [];
    for (const resolve of waiting) resolve();
  }

  #fail(error: unknown): void {
    this.#options.onError?.(
      error instanceof Error ? error : new Error(String(error)),
    );
  }
}
