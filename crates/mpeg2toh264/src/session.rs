//! Streaming a transport stream to fragmented MP4, in one object.
//!
//! This is the surface a browser needs: hand it file chunks, take fragments
//! back, append them to a `SourceBuffer`. Everything between -- demuxing, GOP
//! splitting, transcoding, muxing, and putting the two tracks on a common
//! timeline -- happens here rather than in the caller, because the timeline
//! arithmetic is the part most easily got wrong and it belongs next to the code
//! it constrains.

use std::collections::{HashMap, VecDeque};

use crate::container::adts::{
    aac_frame_count_through_video_time, silent_frame, AacConfig, AacFrame, AacStamp, AdtsStream,
    AudioGain, DualMono, AAC_FRAME_SAMPLES,
};
use crate::container::fmp4::{
    h264_gop_to_fmp4, make_sound_init_segment, make_sound_media_segment, mpeg2_fragment_duration,
    mpeg2_gop_to_fmp4, timed_mpeg2_unit, Fmp4AudioSamples, Fmp4Fragment, Mpeg2VideoTimeline,
    TimedUnit, UnitLeadIn,
};
use crate::container::mpegts::{AudioStream, ElementaryKind, ElementaryPacket, MpegTsAvDemuxer};
use crate::container::rff::RffState;
use crate::error::{bail, Result};
use crate::job::PictureOutput;
use crate::mpeg2::gop_stream::{Mpeg2Gop, Mpeg2GopStream};
use crate::mpeg2::headers::{stream_sequence_description, Interlacing, SequenceDescription};
use crate::round_half_up;
use crate::transcode::{
    IncrementalTranscoder, OpenGopRecovery, Step, TranscodeOptions, TranscodeResult, VideoMode,
};

const TIMESCALE: u64 = 90_000;
/// Put a restart point before one MSE eviction span grows beyond this size.
const MAX_RECOVERY_BYTES: usize = 32 * 1024 * 1024;

/// A hole this short is packet loss at its smallest, and repeating the
/// following access unit across it is less audible than the silence that would
/// otherwise go there. Longer ones are filled with silence instead.
const MAX_CONCEALED_AUDIO_FRAMES: u64 = 8;

/// Beyond this, a jump in the timestamps is not a hole in the recording but a
/// join between two of them. Holding a picture and playing silence across it
/// would make a viewer sit through the whole jump, so it is left as a gap in
/// the presentation instead -- see [`Session::open_a_gap`].
const MAX_HELD_TICKS: i64 = 30 * TIMESCALE as i64;

/// How far sound at another sample rate may begin before the sound in front of
/// it ends and still be taken to follow it, for the rounding of timestamps: a
/// millisecond.
const RATE_JOIN_SLACK_TICKS: i64 = TIMESCALE as i64 / 1000;

/// How much of the sound already read is kept, across every stream of it, for
/// [`Session::replace_audio`] to go back over.
///
/// A `SourceBuffer` holds far more than the few seconds ahead of the playhead:
/// what has been played stays until a browser runs out of room, and a viewer
/// can seek back into it. Chrome gives up a hundred and fifty megabytes of
/// picture before that, which is a minute or two of a broadcast, and two sounds
/// of a broadcast fill this in five.
const MAX_KEPT_SOUND_BYTES: usize = 16 * 1024 * 1024;

/// The PES timestamp field is 33 bits and wraps every 26.5 hours (clause
/// 2.4.3.7), so the distance between two of them is modular.
const PTS_MODULUS: i64 = 1 << 33;

/// Ticks from `origin` to `pts`, across however many wraps lie between them.
fn ticks_since(origin: i64, pts: i64) -> u64 {
    (pts - origin).rem_euclid(PTS_MODULUS) as u64
}

/// Ticks from `origin` to `pts` as a signed distance across the wrap: negative
/// when `pts` lies up to half the clock before `origin`. Comparing the two
/// with `-` or `max` instead would put a timestamp after the wrap about 26
/// hours before an origin that lies before it.
fn signed_ticks_since(origin: i64, pts: i64) -> i64 {
    let ahead = (pts - origin).rem_euclid(PTS_MODULUS);
    if ahead > PTS_MODULUS / 2 {
        ahead - PTS_MODULUS
    } else {
        ahead
    }
}

/// Whether an MPEG-2 video unit holds an I picture, which is what a decoder
/// can start from. Picture headers are the start code `00 00 01 00` followed by
/// a 10-bit temporal reference and then the 3-bit picture coding type, where
/// `001` is I (Table 6-12).
fn holds_intra_picture(data: &[u8]) -> bool {
    data.windows(6)
        .any(|header| header[..4] == [0, 0, 1, 0] && (header[5] >> 3) & 0x7 == 1)
}

/// Field metadata taking effect at one media time.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct VideoScan {
    pub start: f64,
    pub scan: Interlacing,
}

/// One thing to hand to Media Source Extensions.
#[derive(Clone, Debug)]
pub enum Fragment {
    /// An initialization segment, emitted before the media it describes.
    ///
    /// Normally there is one, at the start. A stream that changes its frame
    /// size, its field coding or its aspect ratio cannot be described by it
    /// any longer, so another goes out in front of the first fragment coded
    /// under the new description -- which is a fragment a decoder can start
    /// on, since nothing else can activate it.
    Init {
        data: Vec<u8>,
        /// The MIME type to open the `SourceBuffer` with.
        mime_codec: String,
        /// Coded pixels, before the sample aspect ratio stretches them.
        width: u32,
        height: u32,
        /// The same for the sound, where it is handed out apart and there is
        /// any. See [`Session::with_sound_apart`].
        sound: Option<SoundInit>,
    },
    /// One GOP of media.
    Media {
        data: Vec<u8>,
        /// Where this fragment starts on the presentation timeline, in seconds.
        start: f64,
        /// Whether a decoder can begin here. A player needs this, with `start`,
        /// to evict buffered media without cutting into what is about to play.
        random_access: bool,
        /// Recent PAT/PMT start from which a new session for the same service
        /// can demux this GOP, relative to this session's first input byte.
        restart_offset: Option<u64>,
        video_samples: usize,
        audio_samples: usize,
        /// Picture-accurate field changes in presentation order.
        scans: Vec<VideoScan>,
        /// The sound that goes with it, where that is handed out apart and there
        /// is any. `data` then holds the picture alone, and is empty where the
        /// unit yielded none.
        sound: Option<Vec<u8>>,
    },
    /// A private PES payload selected from the same service as the media.
    /// It is kept out of fMP4 and exposed to browser consumers as an event.
    PrivateStream {
        stream_id: u8,
        pid: u16,
        data: Vec<u8>,
        /// Absolute 90 kHz timestamp, supplemented from accompanying media for
        /// an untimed character-superimpose PES.
        pts: Option<u64>,
    },
}

/// An initialization segment for the sound on its own.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SoundInit {
    pub data: Vec<u8>,
    /// The MIME type to open the `SourceBuffer` with.
    pub mime_codec: String,
}

/// Sound to be laid over what a `SourceBuffer` already holds of it.
#[derive(Clone, Debug)]
pub struct SoundSegment {
    /// What to append first, where the segment is not described by what went
    /// before it.
    pub init: Option<SoundInit>,
    pub data: Vec<u8>,
    /// Where it starts on the presentation timeline, in seconds.
    pub start: f64,
    pub samples: usize,
}

/// What the video of one unit turns into, and what the muxer needs to know
/// about it.
///
/// Both paths cut the same source pictures out of a unit -- the passthrough one
/// keeps damaged slices, which are the decoder's business rather than this
/// crate's, and is otherwise the same walk -- so the timeline underneath is the
/// same. They differ in what covers the display slots of an open GOP's leading
/// pictures where a fragment opens the presentation: the transcoder puts an
/// extra copy of its IDR there, and passthrough simply shows its first picture
/// for longer.
enum UnitPlan {
    Transcode(TimedUnit),
    Passthrough(TimedUnit),
}

impl UnitPlan {
    fn timed(&self) -> &TimedUnit {
        match self {
            Self::Transcode(unit) | Self::Passthrough(unit) => unit,
        }
    }

    fn timeline(&self) -> &Mpeg2VideoTimeline {
        &self.timed().unit.timeline
    }

    fn timeline_mut(&mut self) -> &mut Mpeg2VideoTimeline {
        match self {
            Self::Transcode(unit) | Self::Passthrough(unit) => &mut unit.unit.timeline,
        }
    }

    fn lead_in(&self, starts_at_idr: bool) -> UnitLeadIn {
        match (self, starts_at_idr) {
            (_, false) => UnitLeadIn::None,
            (Self::Transcode(_), true) => UnitLeadIn::IdrClone,
            (Self::Passthrough(_), true) => UnitLeadIn::FirstPicture,
        }
    }
}

/// How far a caller driving the session itself has got through its input.
///
/// The end of the input is three steps rather than one: the demuxer's last
/// packets still go in the ordinary way, then what the group splitter and the
/// ADTS reader are holding goes in, and only then does the final flush run.
/// [`Session::finish`] walks those in a single call; a deferred caller can be
/// suspended in the middle of any of them, so where it is has to be written
/// down.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Ordinary input; more may still arrive.
    Feeding,
    /// The demuxer has been flushed and its last packets are going in.
    Draining,
    /// Everything is in, and what is left is the final flush.
    Finishing,
    Done,
}

/// A unit that is going out, waiting only for its video to be converted.
struct Ready {
    gop: Mpeg2Gop,
    audio: Vec<AacFrame>,
    plan: UnitPlan,
    starts_at_idr: bool,
}

/// How far a session got, for a caller converting the pictures itself.
///
/// The conversion of a unit is the one part of this that need not happen here,
/// and in a browser it is the part worth not happening here: it is most of the
/// work, and it divides into pictures that have nothing to say to each other.
/// So a session driven this way stops when it reaches one, hands out the
/// pictures, and waits to be given them back.
pub enum Progress {
    /// Nothing is owed. Feed more input.
    Idle(Vec<Fragment>),
    /// Convert these and call [`Session::complete`] with one output per job,
    /// in the same order.
    Pending {
        fragments: Vec<Fragment>,
        jobs: Vec<Vec<u8>>,
    },
}

impl Progress {
    /// The fragments either way, for a caller that hands them on before
    /// looking at what is still owed.
    pub fn fragments(&mut self) -> Vec<Fragment> {
        match self {
            Self::Idle(fragments) => std::mem::take(fragments),
            Self::Pending { fragments, .. } => std::mem::take(fragments),
        }
    }
}

/// The access units one packet of a sound stream completed.
struct KeptPacket {
    pid: u16,
    /// Counted across every sound stream together. See [`AacStamp::packet`].
    number: u64,
    pts: Option<u64>,
    frames: Vec<AacFrame>,
    /// The same access units taken from the second service, where there is one.
    second: Option<Vec<AacFrame>>,
}

impl KeptPacket {
    fn frames(&self, service: DualMono) -> &[AacFrame] {
        match (service, &self.second) {
            (DualMono::Sub, Some(second)) => second,
            _ => &self.frames,
        }
    }

    fn bytes(&self) -> usize {
        let frames = self.frames.iter().chain(self.second.iter().flatten());
        frames.map(|frame| frame.data.len()).sum()
    }
}

/// An access unit whose place on the audio track is known, which is what the
/// access units of another sound stream are placed by.
#[derive(Clone, Copy)]
struct Anchor {
    /// Which access unit of the track it is.
    index: i64,
    stamp: AacStamp,
}

/// How the video reaches the MP4.
enum VideoPipeline {
    Transcode(IncrementalTranscoder),
    /// Carried through as MPEG-2, where an intra picture is already everything
    /// a recovery point has to be: nothing is flushed, nothing is coded, and
    /// the pictures around it are the source's own.
    Passthrough {
        /// The transcoder's `awaiting_idr` under another name: no picture can
        /// be carried until one arrives that a decoder can start on.
        awaiting_intra: bool,
        /// A periodic restart point is due, and goes to the next unit that
        /// opens with an intra picture.
        recovery_pending: bool,
        split_field_samples: bool,
    },
}

impl VideoPipeline {
    /// Whether the next unit has to be one a decoder can begin at. The MP4
    /// timeline has to reach the same verdict on the same pictures, so it asks.
    fn awaiting_random_access(&self) -> bool {
        match self {
            Self::Transcode(transcoder) => transcoder.awaiting_random_access(),
            Self::Passthrough { awaiting_intra, .. } => *awaiting_intra,
        }
    }

    fn request_recovery_point(&mut self) {
        match self {
            Self::Transcode(transcoder) => transcoder.request_recovery_point(),
            Self::Passthrough {
                recovery_pending, ..
            } => *recovery_pending = true,
        }
    }

    /// Begin again at the next picture a decoder can start on.
    ///
    /// Asked for when what follows is coded under a description the one in
    /// force cannot serve, and when a hole has to be held over: the sample that
    /// does the holding is the one covering a random access point's leading
    /// display slots, and a unit that continues the one before it has none.
    ///
    /// Nothing before the restart is thrown away: the fragments already out
    /// keep playing, and the ones after them open a new description on the same
    /// timeline. What cannot be carried across it is prediction, so the video
    /// waits for a picture that needs none -- an IDR on the transcoding path,
    /// and an intra picture on the one that carries MPEG-2 through.
    fn request_random_access(&mut self) {
        match self {
            Self::Transcode(transcoder) => transcoder.request_random_access_point(),
            Self::Passthrough { awaiting_intra, .. } => *awaiting_intra = true,
        }
    }

    /// Put the parameter sets in front of the next unit again, whether or not
    /// what they say has changed, so the fragment it becomes carries an
    /// initialization segment.
    ///
    /// Only the transcoding path has to be told. The passthrough one is asked
    /// for the segment directly, since every unit it carries opens with the
    /// sequence header the segment would be built from.
    fn describe_again(&mut self) {
        match self {
            Self::Transcode(transcoder) => transcoder.request_description(),
            Self::Passthrough { .. } => {}
        }
    }

    fn split_field_samples(&self) -> bool {
        match self {
            Self::Transcode(transcoder) => transcoder.split_field_samples(),
            Self::Passthrough {
                split_field_samples,
                ..
            } => *split_field_samples,
        }
    }

    fn errors(&self) -> u64 {
        match self {
            Self::Transcode(transcoder) => transcoder.errors(),
            // Nothing is decoded here, so nothing malformed is found.
            Self::Passthrough { .. } => 0,
        }
    }
}

/// What presentation time zero stands for, when the caller has not handed the
/// session an origin of its own. Set with [`Session::with_time_zero`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TimeZero {
    /// One decode lead ahead of whichever of the opening video and the opening
    /// sound comes first, so that the first fragment's decode timeline has room
    /// in front of its display. Times are measured from there, which is the
    /// timeline the fragments have always carried.
    #[default]
    Preroll,
    /// The PES timestamp of the first video picture. A picture the opening
    /// fragment displays at once starts at zero, so a player's clock reads the
    /// source's own time. Sound that began before it is dropped up to that
    /// point, and the decode lead of the opening fragment is paid from its
    /// composition offsets rather than from time before zero.
    FirstVideoPicture,
}

/// Everything kept of a sound stream, with its place on the track.
struct RelaidSound {
    frames: Vec<(i64, AacFrame)>,
    /// Whether any of it carried two services to choose between.
    has_second: bool,
    /// Where the last stretch was measured from, and the access unit after it.
    clock: Anchor,
    next: i64,
    sample_rate: u32,
}

/// Where on the audio track a packet stamped `pts` begins, in access units.
///
/// Measured from the nearer of the two anchors that arrived around it: past a
/// jump in the timestamps, one of them is on the far side. `None` where neither
/// is near enough to be measured from.
fn place(anchors: &[Anchor], pts: u64, packet: u64, unit: f64) -> Option<f64> {
    let after = anchors.partition_point(|anchor| anchor.stamp.packet <= packet);
    let around = [after.checked_sub(1), Some(after)];
    around
        .into_iter()
        .filter_map(|at| anchors.get(at?))
        .map(|anchor| {
            let ahead = signed_ticks_since(anchor.stamp.pts as i64, pts as i64);
            (ahead.abs(), anchor.index as f64 + ahead as f64 / unit)
        })
        .min_by_key(|&(distance, _)| distance)
        .filter(|&(distance, _)| distance <= MAX_HELD_TICKS)
        .map(|(_, at)| at)
}

fn sound_init(config: &AacConfig) -> SoundInit {
    let (data, mime_codec) = make_sound_init_segment(config);
    SoundInit { data, mime_codec }
}

/// Stamp the access units of one packet, the first of which is `covered` units
/// into it.
fn stamp_frames(frames: &mut [AacFrame], packet: AacStamp, covered: u64, unit: f64) {
    for (at, frame) in frames.iter_mut().enumerate() {
        let into = round_half_up((covered + at as u64) as f64 * unit) as u64;
        frame.stamp = Some(AacStamp {
            pts: (packet.pts + into) % PTS_MODULUS as u64,
            packet: packet.packet,
        });
    }
}

/// Streaming transcode of one transport stream.
pub struct Session {
    demuxer: MpegTsAvDemuxer,
    gops: Mpeg2GopStream,
    adts: AdtsStream,
    video: VideoPipeline,
    recovery_point_gop_interval: usize,
    open_gop_recovery: OpenGopRecovery,

    sequence_number: u32,
    /// Where the next fragment starts, in 90 kHz ticks.
    video_presentation_start: u64,
    /// Access units laid down since `audio_origin_ticks`, all of them at
    /// `audio_track_rate`.
    audio_frames_emitted: u64,
    /// The sample rate the track is being counted in, once anything is on it.
    audio_track_rate: Option<u32>,
    gops_emitted: usize,
    media_bytes_since_random_access: usize,
    initialized: bool,
    /// What the initialization segment that went out describes, and so what a
    /// unit has to be coded under to play against it.
    described: Option<SequenceDescription>,
    /// The same for the sound, which that segment describes as well.
    described_audio: Option<AacConfig>,
    /// Whether the next fragment has to carry an initialization segment: the
    /// first one does, and so does the first one after a stream changes what
    /// its sequence header says.
    describe_pending: bool,

    pending_gops: Vec<Mpeg2Gop>,
    pending_audio: Vec<AacFrame>,
    audio_config: Option<AacConfig>,
    /// The sound read so far, of every stream the service offers, back to where
    /// [`MAX_KEPT_SOUND_BYTES`] runs out.
    kept_sound: VecDeque<KeptPacket>,
    /// What reads each of those streams, by PID, whether or not it is the one
    /// the fragments are made from.
    sound_readers: HashMap<u16, AdtsStream>,
    kept_sound_bytes: usize,
    sound_packets: u64,
    /// Where the sound that has gone out was put, one per packet of it, as far
    /// back as `kept_sound` goes.
    anchors: VecDeque<Anchor>,

    /// The unit whose pictures a deferred caller is converting. Nothing else
    /// can go out until they come back, because everything after this unit is
    /// measured from where it ends.
    converting: Option<Ready>,
    /// Packets a deferred caller's input has produced but that have not been
    /// packaged yet. They go in one at a time; see [`Session::pump`].
    pending_packets: VecDeque<ElementaryPacket>,
    /// How far a deferred caller has got through its input.
    phase: Phase,

    /// PES timestamp of the first audio packet, in 90 kHz units.
    audio_start_pts: Option<u64>,
    /// PES timestamp of the first video packet that carries one, in file
    /// order. It is the time zero of [`TimeZero::FirstVideoPicture`], which is
    /// known before any picture has been decoded.
    first_video_pts: Option<u64>,
    /// Which elementary stream the sound is being read from, so that a
    /// programme moving it to another one is noticed.
    audio_pid: Option<u16>,
    /// PTS and frame count used to notice missing AAC access units.
    audio_clock_start_pts: Option<u64>,
    audio_clock_frames: u64,
    audio_clock_sample_rate: Option<u32>,
    /// Whether the sound is being joined from another elementary stream, and so
    /// may be carrying moments that have already been laid down.
    audio_realigning: bool,
    /// What the next access unit to be kept is to be given as its
    /// [`AacFrame::lag`].
    audio_lag: u32,
    /// Where the audio track begins on the shared timeline, once it is fixed,
    /// or where it was when its sample rate last changed.
    audio_origin_ticks: u64,
    /// The PES timestamp presentation time zero stands for. Supplied by a
    /// caller resuming mid-file, and worked out from the stream otherwise.
    timeline_origin: Option<i64>,
    time_zero: TimeZero,
    /// See [`Session::with_sound_apart`].
    sound_apart: bool,
    timelines_aligned: bool,
    /// Sound frames at the front of the track that begin before the origin,
    /// which are dropped rather than placed. See [`Session::place_audio`].
    audio_frames_before_origin: u64,

    /// Where the next unit's first display slot is expected, in the source's
    /// own timestamps. A unit that opens later than this has a hole in front of
    /// it -- pictures the recording lost, or ones that would not decode.
    ///
    /// It moves only when a fragment goes out, so a unit that yields none
    /// leaves its own span to be counted as part of the next one's hole.
    expected_pts: Option<i64>,
    /// Source field clock and the end time already committed across GOPs.
    rff: RffState,
}

impl Session {
    pub fn new(options: TranscodeOptions) -> Self {
        Self::anchored(options, None)
    }

    /// Take one named service out of a transport stream that carries several.
    ///
    /// A recording of a broadcast is not always of one programme: a
    /// broadcaster's sub-channel rides in the same transport stream with its
    /// own video and its own audio. Without being told which to take, the
    /// session takes whichever program map turns up first, which is stable for
    /// a given recording but is not a choice anyone made.
    pub fn for_service(
        options: TranscodeOptions,
        origin_ticks: Option<u64>,
        service_id: Option<u16>,
    ) -> Self {
        Self {
            demuxer: MpegTsAvDemuxer::for_service(service_id).with_other_audio(),
            ..Self::anchored(options, origin_ticks)
        }
    }

    /// The service the fragments are being made from, once a program map has
    /// named it, and every service the stream has announced.
    pub fn service_id(&self) -> Option<u16> {
        self.demuxer.service_id()
    }

    pub fn service_ids(&self) -> &[u16] {
        self.demuxer.service_ids()
    }

    /// Every sound stream the chosen service offers, and which of them the
    /// fragments are being made from.
    pub fn audio_streams(&self) -> &[AudioStream] {
        self.demuxer.audio_streams()
    }

    pub fn audio_pid(&self) -> Option<u16> {
        self.demuxer.audio_pid()
    }

    /// Take the sound from another of the service's streams from here on.
    ///
    /// Only from here on: the fragments already made carry the sound that was
    /// chosen when they were made, and they have been appended. What changes is
    /// what the next fragment is built from -- and where the two streams are
    /// described differently, which a bilingual broadcast's second sound often
    /// is, that fragment carries an initialization segment saying so, exactly as
    /// a programme boundary that changes the sound does.
    pub fn select_audio(&mut self, pid: u16) {
        self.demuxer.select_audio(pid);
    }

    /// Whether the sound being read carries two services in one stream rather
    /// than a stereo pair, as the frames read so far had it.
    ///
    /// The program map says so too, in the audio component descriptor, and says
    /// it before a frame has been read -- see [`AudioStream::dual_mono`]. This
    /// is the stream itself, which is what a broadcast that turns dual mono on
    /// within a programme leaves the map disagreeing with.
    pub fn audio_is_dual_mono(&self) -> bool {
        self.adts.is_dual_mono()
    }

    /// Take the sound of a dual-mono stream from this service from here on.
    ///
    /// Both services are rebuilt into the same two-channel configuration, so
    /// unlike moving to another elementary stream this describes nothing anew:
    /// the frames on either side of the change sit in the same fragment as
    /// readily as in two.
    pub fn select_dual_mono(&mut self, service: DualMono) {
        self.adts.select_dual_mono(service);
    }

    /// Take the sound from another stream, or from another service of a
    /// dual-mono one, in the fragments already out as well as in the ones to
    /// come. `None` leaves that half of the choice as it is, and `from` is how
    /// far back on the presentation timeline, in seconds, there is anything left
    /// to replace.
    ///
    /// What comes back goes into the `SourceBuffer` the sound has been going
    /// into, after everything handed out before it. Coded frames take the place
    /// of the ones at the same times, so what is heard changes at the playhead
    /// rather than at however far past it the conversion has run, and the
    /// picture, which is in a buffer of its own, is not touched. It reaches back
    /// as far as the sound has been kept, which is behind the playhead too, so
    /// seeking back does not bring the old sound with it.
    ///
    /// Nothing comes back where there is nothing to replace: the choice is the
    /// one in force, or nothing has gone out yet. It is then the same as
    /// [`Self::select_audio`] and [`Self::select_dual_mono`], as it is for a
    /// stream at a sample rate of its own, whose access units do not fall where
    /// the ones they would replace did, and for a session that hands the sound
    /// out with the picture.
    ///
    /// The pictures of a unit being converted by the caller have its sound
    /// waiting beside them, so this is refused until they are handed back.
    pub fn replace_audio(
        &mut self,
        pid: Option<u16>,
        service: Option<DualMono>,
        from: f64,
    ) -> Result<Vec<SoundSegment>> {
        self.expect_nothing_in_flight()?;
        let wanted = pid.or(self.demuxer.audio_pid());
        let service = service.unwrap_or(self.adts.dual_mono());
        let moves = wanted != self.demuxer.audio_pid();
        if !moves && service == self.adts.dual_mono() {
            // Still a choice, for a program map that has yet to come, and one
            // that takes the place of any other still waiting to take effect.
            if let Some(pid) = pid {
                self.select_audio(pid);
            }
            return Ok(Vec::new());
        }
        let relaid = match (wanted, &self.described_audio) {
            (Some(wanted), Some(described))
                if self.sound_apart
                    && self.initialized
                    && self.audio_frames_before_origin == 0
                    && self.audio_track_rate == Some(described.sample_rate) =>
            {
                self.relay_sound(wanted, service, described.sample_rate)
            }
            _ => None,
        };
        let Some(relaid) =
            relaid.filter(|_| wanted.is_some_and(|wanted| self.demuxer.exchange_audio(wanted)))
        else {
            if let Some(pid) = pid {
                self.select_audio(pid);
            }
            self.select_dual_mono(service);
            return Ok(Vec::new());
        };
        // The reader has been over the same bytes and stands where they end, so
        // what comes next is read as if this had been the choice all along.
        let changes = moves || relaid.has_second;
        if let Some(reader) = wanted.and_then(|pid| self.sound_readers.get(&pid)) {
            self.adts = reader.clone();
        }
        self.adts.select_dual_mono(service);
        self.audio_pid = wanted;
        self.audio_realigning = false;
        self.audio_lag = 0;
        self.audio_clock_start_pts = Some(relaid.clock.stamp.pts);
        self.audio_clock_frames = (relaid.next - relaid.clock.index) as u64;
        self.audio_clock_sample_rate = Some(relaid.sample_rate);
        if !changes {
            return Ok(Vec::new());
        }

        let emitted = self.audio_frames_emitted as i64;
        // The first access unit that is not over by then.
        let origin = self.audio_decode_time_at(0, relaid.sample_rate) as f64;
        let from = (from * relaid.sample_rate as f64 - origin) / AAC_FRAME_SAMPLES as f64;
        let from = from.floor() as i64;
        self.pending_audio.clear();
        let mut out = Vec::new();
        // One run for each stretch without a hole in it and under one
        // configuration, since that is all one segment can hold.
        let mut run: Vec<AacFrame> = Vec::new();
        let mut run_start = 0;
        self.anchors.clear();
        for (index, frame) in relaid.frames {
            self.audio_config = Some(frame.config.clone());
            if index >= emitted {
                self.pending_audio.push(frame);
                continue;
            }
            if index < 0 {
                continue;
            }
            self.note_anchor(index, &frame);
            if index < from {
                continue;
            }
            let joins = run.first().is_some_and(|first| {
                first.config == frame.config && run_start + run.len() as i64 == index
            });
            if !joins {
                self.lay_over(run_start, std::mem::take(&mut run), &mut out);
                run_start = index;
            }
            run.push(frame);
        }
        self.lay_over(run_start, run, &mut out);
        Ok(out)
    }

    /// Put one run of access units over the ones at the same times.
    fn lay_over(&mut self, index: i64, frames: Vec<AacFrame>, out: &mut Vec<SoundSegment>) {
        let Some(config) = frames.first().map(|frame| frame.config.clone()) else {
            return;
        };
        let init = (self.described_audio.as_ref() != Some(&config)).then(|| sound_init(&config));
        self.described_audio = Some(config.clone());
        let samples = frames.len();
        let base_decode_time = self.audio_decode_time_at(index as u64, config.sample_rate);
        let start = base_decode_time as f64 / config.sample_rate as f64;
        let track = Fmp4AudioSamples {
            config,
            samples: frames.into_iter().map(|frame| frame.data).collect(),
            base_decode_time,
        };
        out.push(SoundSegment {
            init,
            data: make_sound_media_segment(&track, self.sequence_number),
            start,
            samples,
        });
        self.sequence_number += 1;
    }

    /// Say where on the audio track each access unit kept of a sound stream
    /// belongs.
    ///
    /// The place comes from the sound that is on the track already: a packet is
    /// measured against the access unit the source sent nearest to it. That
    /// keeps the new sound where the old one was even where the timestamps
    /// jump, which is where neither stream says on its own how far along the
    /// track it is.
    ///
    /// `None` where the stream cannot take the place of the one on the track.
    fn relay_sound(&self, pid: u16, service: DualMono, sample_rate: u32) -> Option<RelaidSound> {
        let emitted = self.audio_frames_emitted as i64;
        let pending = self
            .pending_audio
            .iter()
            .take_while(|frame| frame.config.sample_rate == sample_rate)
            .enumerate()
            .filter_map(|(at, frame)| {
                Some(Anchor {
                    index: emitted + at as i64,
                    stamp: frame.stamp?,
                })
            });
        let anchors: Vec<Anchor> = self.anchors.iter().copied().chain(pending).collect();
        let unit = (AAC_FRAME_SAMPLES * TIMESCALE) as f64 / sample_rate as f64;
        let mut frames: Vec<(i64, AacFrame)> = Vec::new();
        // Where the current stretch was measured from, how far off a whole
        // access unit it began, and which access unit comes next.
        let mut clock: Option<(Anchor, f64)> = None;
        let mut next = 0;
        let mut has_second = false;
        for packet in self.kept_sound.iter().filter(|packet| packet.pid == pid) {
            let mut read = packet.frames(service).to_vec();
            has_second |= packet.second.is_some();
            let Some(first) = read.first().cloned() else {
                continue;
            };
            if read
                .iter()
                .any(|frame| frame.config.sample_rate != sample_rate)
            {
                return None;
            }
            if let Some(pts) = packet.pts {
                let Some(at) = place(&anchors, pts, packet.number, unit) else {
                    continue;
                };
                let stamp = AacStamp {
                    pts,
                    packet: packet.number,
                };
                let resync = |at: f64| {
                    let index = round_half_up(at) as i64;
                    (Anchor { index, stamp }, at - index as f64)
                };
                let (_, phase) = *clock.get_or_insert_with(|| {
                    let started = resync(at);
                    next = started.0.index;
                    started
                });
                let index = round_half_up(at - phase) as i64;
                let missing = index - next;
                if missing < 0 {
                    // Covered already, whole or in part.
                    read.drain(..((-missing) as usize).min(read.len()));
                    if (-missing) as f64 * unit > MAX_HELD_TICKS as f64 {
                        return None;
                    }
                    if read.is_empty() {
                        continue;
                    }
                } else if missing as u64 <= MAX_CONCEALED_AUDIO_FRAMES {
                    for _ in 0..missing {
                        frames.push((next, first.clone()));
                        next += 1;
                    }
                } else if missing as f64 * unit <= MAX_HELD_TICKS as f64 {
                    if let Some(silence) = silent_frame(&first.config) {
                        for _ in 0..missing {
                            frames.push((next, silence.clone()));
                            next += 1;
                        }
                    }
                } else {
                    let started = resync(at);
                    next = started.0.index;
                    clock = Some(started);
                }
                stamp_frames(&mut read, stamp, (-missing).max(0) as u64, unit);
            } else if clock.is_none() {
                // Nothing says where this belongs yet.
                continue;
            }
            for frame in read {
                frames.push((next, frame));
                next += 1;
            }
        }
        clock.map(|(clock, _)| RelaidSound {
            frames,
            has_second,
            clock,
            next,
            sample_rate,
        })
    }

    /// Read one packet of sound and keep what is in it for
    /// [`Self::replace_audio`].
    ///
    /// The stream the fragments are made from is read here as well as on its way
    /// to them, by a reader of its own: what goes to the fragments is measured
    /// against the clock as it goes and cannot be gone back over. It is a few
    /// milliseconds of work to the second, and reading minutes of sound only
    /// once somebody asks for it would keep them waiting.
    fn keep_sound(&mut self, packet: &ElementaryPacket) -> u64 {
        let number = self.sound_packets;
        self.sound_packets += 1;
        if !self.sound_apart {
            return number;
        }
        let gain = self.adts.audio_gain();
        let reader = self.sound_readers.entry(packet.pid).or_insert_with(|| {
            let mut reader = AdtsStream::new();
            reader.set_audio_gain(gain);
            reader
        });
        if packet.discontinuity {
            reader.discard_pending();
        }
        // Where the services part is only known once the packet is read, so the
        // second is read by going over it again from where the first started.
        let mut again = reader.clone();
        let Ok(frames) = reader.push(&packet.data) else {
            // Not a sound this can carry. Refusing it is for whoever asks to
            // hear it, not for a stream that is only being kept.
            self.sound_readers.remove(&packet.pid);
            return number;
        };
        let second = reader.is_dual_mono().then(|| {
            again.select_dual_mono(DualMono::Sub);
            again.push(&packet.data).unwrap_or_default()
        });
        let kept = KeptPacket {
            pid: packet.pid,
            number,
            pts: packet.pts,
            frames,
            second,
        };
        self.kept_sound_bytes += kept.bytes();
        self.kept_sound.push_back(kept);
        while self.kept_sound_bytes > MAX_KEPT_SOUND_BYTES {
            let Some(oldest) = self.kept_sound.pop_front() else {
                break;
            };
            self.kept_sound_bytes -= oldest.bytes();
            while self
                .anchors
                .front()
                .is_some_and(|anchor| anchor.stamp.packet < oldest.number)
            {
                self.anchors.pop_front();
            }
        }
        number
    }

    /// Remember where one access unit went, if it is the first of its packet.
    fn note_anchor(&mut self, index: i64, frame: &AacFrame) {
        let Some(stamp) = frame.stamp else {
            return;
        };
        if self
            .anchors
            .back()
            .is_none_or(|last| last.stamp.packet != stamp.packet)
        {
            self.anchors.push_back(Anchor { index, stamp });
        }
    }

    /// Raise the sound of every audio frame read from here on. See
    /// [`AudioGain`]. Nothing about the sound's description changes, so this
    /// can be set at any point without a new initialization segment.
    pub fn set_audio_gain(&mut self, gain: AudioGain) {
        self.adts.set_audio_gain(gain);
        for reader in self.sound_readers.values_mut() {
            reader.set_audio_gain(gain);
        }
    }

    pub fn dropped(&self) -> u64 {
        self.demuxer.dropped()
    }
    pub fn scrambled(&self) -> u64 {
        self.demuxer.scrambled()
    }
    pub fn errors(&self) -> u64 {
        self.demuxer.errors()
    }
    pub fn transcoder_errors(&self) -> u64 {
        self.video.errors()
    }

    /// Start a session whose timeline is measured from a PES timestamp of the
    /// caller's choosing, rather than from wherever this input happens to open.
    ///
    /// This is what makes a stream that begins mid-file playable: fed the
    /// origin an earlier session reported, the fragments it produces carry the
    /// presentation times they hold in the whole file, and a player can append
    /// them where the viewer asked to be.
    pub fn anchored(options: TranscodeOptions, origin_ticks: Option<u64>) -> Self {
        Self {
            demuxer: MpegTsAvDemuxer::new().with_other_audio(),
            gops: Mpeg2GopStream::new(),
            adts: AdtsStream::new(),
            video: match options.video {
                VideoMode::Transcode => {
                    VideoPipeline::Transcode(IncrementalTranscoder::new(options))
                }
                VideoMode::Passthrough => VideoPipeline::Passthrough {
                    awaiting_intra: true,
                    recovery_pending: false,
                    split_field_samples: options.split_field_samples,
                },
            },
            recovery_point_gop_interval: options.recovery_interval,
            open_gop_recovery: options.open_gop_recovery,
            sequence_number: 1,
            video_presentation_start: 0,
            audio_frames_emitted: 0,
            audio_track_rate: None,
            gops_emitted: 0,
            media_bytes_since_random_access: 0,
            initialized: false,
            described: None,
            described_audio: None,
            describe_pending: true,
            pending_gops: Vec::new(),
            pending_audio: Vec::new(),
            audio_config: None,
            kept_sound: VecDeque::new(),
            sound_readers: HashMap::new(),
            kept_sound_bytes: 0,
            sound_packets: 0,
            anchors: VecDeque::new(),
            converting: None,
            pending_packets: VecDeque::new(),
            phase: Phase::Feeding,
            audio_start_pts: None,
            first_video_pts: None,
            audio_pid: None,
            audio_clock_start_pts: None,
            audio_clock_frames: 0,
            audio_clock_sample_rate: None,
            audio_realigning: false,
            audio_lag: 0,
            audio_origin_ticks: 0,
            timeline_origin: origin_ticks.map(|ticks| ticks as i64),
            time_zero: TimeZero::Preroll,
            sound_apart: false,
            timelines_aligned: false,
            audio_frames_before_origin: 0,
            expected_pts: None,
            rff: RffState::default(),
        }
    }

    /// The PES timestamp presentation time zero stands for, once the opening
    /// fragment has fixed it. Hand it to [`Session::anchored`] to continue this
    /// timeline from somewhere else in the same file.
    pub fn origin_ticks(&self) -> Option<u64> {
        self.timeline_origin
            .map(|origin| origin.rem_euclid(PTS_MODULUS) as u64)
    }

    /// Choose what presentation time zero stands for. See [`TimeZero`].
    ///
    /// Only the opening fragment fixes the origin, so this has to be called
    /// before any input is pushed. A session anchored to an origin it was given
    /// keeps that origin whatever is chosen here.
    pub fn with_time_zero(mut self, time_zero: TimeZero) -> Self {
        self.time_zero = time_zero;
        self
    }

    /// Hand the sound out in segments of its own, beside the picture's rather
    /// than in the same ones, so that each can go into its own `SourceBuffer`.
    ///
    /// That is what [`Self::replace_audio`] takes. A `SourceBuffer` holding both
    /// tracks takes appends to them as one run of the timeline: going back over
    /// the sound goes back over the picture as well, and Chrome removes what it
    /// held of that from there on.
    pub fn with_sound_apart(mut self) -> Self {
        self.sound_apart = true;
        self
    }

    /// Feed the next slice of the transport stream, taking back whatever
    /// fragments it completed. A chunk that completes nothing returns nothing;
    /// that is normal and not an error.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Fragment>> {
        let packets = self.demuxer.push(chunk)?;
        let mut out = Vec::new();
        self.consume_elementary(packets, &mut out)?;
        Ok(out)
    }

    /// Flush everything held back, at end of input.
    pub fn finish(&mut self) -> Result<Vec<Fragment>> {
        let packets = self.demuxer.finish()?;
        let mut out = Vec::new();
        self.consume_elementary(packets, &mut out)?;

        self.pending_gops.extend(self.gops.finish());
        let final_audio = self.adts.finish()?;
        if self.audio_config.is_none() {
            self.audio_config = final_audio.first().map(|frame| frame.config.clone());
        }
        self.pending_audio.extend(final_audio);
        self.flush_pending(true, &mut out)?;
        Ok(out)
    }

    /// [`Self::push`], for a caller that will convert the pictures itself.
    ///
    /// Returns [`Progress::Pending`] as soon as a unit needs its video coded,
    /// and nothing more comes out of the session until those pictures are
    /// handed back to [`Self::complete`].
    pub fn push_deferred(&mut self, chunk: &[u8]) -> Result<Progress> {
        self.expect_nothing_in_flight()?;
        if self.phase != Phase::Feeding {
            bail!("the session has already been told the input has ended");
        }
        let packets = self.demuxer.push(chunk)?;
        self.pending_packets.extend(packets);
        self.pump(Vec::new())
    }

    /// [`Self::finish`], for the same caller. Call it until it returns
    /// [`Progress::Idle`].
    pub fn finish_deferred(&mut self) -> Result<Progress> {
        self.expect_nothing_in_flight()?;
        if self.phase == Phase::Feeding {
            self.pending_packets.extend(self.demuxer.finish()?);
            self.phase = Phase::Draining;
        }
        self.pump(Vec::new())
    }

    /// Hand back one converted picture per job, in the order they were given
    /// out, and carry on.
    pub fn complete(&mut self, outputs: &[PictureOutput]) -> Result<Progress> {
        let Some(converting) = self.converting.take() else {
            bail!("no pictures were asked for");
        };
        let VideoPipeline::Transcode(transcoder) = &mut self.video else {
            bail!("the passthrough pipeline converts no pictures");
        };
        match transcoder.complete(&converting.gop.data, outputs)? {
            Step::Again(jobs) => {
                self.converting = Some(converting);
                Ok(Progress::Pending {
                    fragments: Vec::new(),
                    jobs,
                })
            }
            Step::Done(h264) => {
                let mut out = Vec::new();
                self.finish_gop(converting, Some(*h264), &mut out)?;
                self.pump(out)
            }
        }
    }

    /// Take the demuxed packets in one at a time, packaging whatever each of
    /// them completes, and stop at the first unit whose pictures have to be
    /// converted.
    ///
    /// One packet at a time because that is what [`Self::push`] does, and the
    /// two have to reach the same fragments: how much audio a fragment carries
    /// is worked out from what has arrived when its group of pictures goes out,
    /// so taking a whole chunk in before packaging any of it would put audio in
    /// a fragment that ran ahead of it.
    fn pump(&mut self, mut out: Vec<Fragment>) -> Result<Progress> {
        loop {
            match self.advance(self.phase == Phase::Finishing, out)? {
                pending @ Progress::Pending { .. } => return Ok(pending),
                Progress::Idle(fragments) => out = fragments,
            }
            if let Some(packet) = self.pending_packets.pop_front() {
                self.ingest_packet(packet, &mut out)?;
                continue;
            }
            match self.phase {
                // More input may still arrive, so what is held back stays back.
                Phase::Feeding => return Ok(Progress::Idle(out)),
                Phase::Draining => {
                    // Everything the demuxer had is in. What the group splitter
                    // and the ADTS reader are still holding goes in now, and
                    // the last fragments take whatever is left over.
                    self.pending_gops.extend(self.gops.finish());
                    let final_audio = self.adts.finish()?;
                    if self.audio_config.is_none() {
                        self.audio_config = final_audio.first().map(|frame| frame.config.clone());
                    }
                    self.pending_audio.extend(final_audio);
                    self.phase = Phase::Finishing;
                }
                Phase::Finishing | Phase::Done => {
                    self.phase = Phase::Done;
                    return Ok(Progress::Idle(out));
                }
            }
        }
    }

    /// Package whatever is ready, stopping at the first unit whose pictures
    /// have to be converted.
    fn advance(&mut self, final_flush: bool, mut out: Vec<Fragment>) -> Result<Progress> {
        while let Some(ready) = self.take_ready(final_flush)? {
            let VideoPipeline::Transcode(transcoder) = &mut self.video else {
                // Passthrough codes nothing, so there is never anything to wait
                // for and the unit goes out as it stands.
                self.finish_gop(ready, None, &mut out)?;
                continue;
            };
            let jobs = transcoder.begin(&ready.gop.data)?;
            self.converting = Some(ready);
            return Ok(Progress::Pending {
                fragments: out,
                jobs,
            });
        }
        Ok(Progress::Idle(out))
    }

    fn expect_nothing_in_flight(&self) -> Result<()> {
        if self.converting.is_some() {
            bail!("pictures from the previous unit have not been handed back");
        }
        Ok(())
    }

    fn consume_elementary(
        &mut self,
        packets: Vec<ElementaryPacket>,
        out: &mut Vec<Fragment>,
    ) -> Result<()> {
        for packet in packets {
            self.ingest_packet(packet, out)?;
            self.flush_pending(false, out)?;
        }
        Ok(())
    }

    fn ingest_packet(&mut self, packet: ElementaryPacket, out: &mut Vec<Fragment>) -> Result<()> {
        {
            match packet.kind {
                ElementaryKind::Video => {
                    if self.first_video_pts.is_none() {
                        self.first_video_pts = packet.pts;
                    }
                    if packet.damaged_previous_pes {
                        self.pending_gops
                            .extend(self.gops.take_complete_prefix_before_gap());
                    }
                    let units = self.gops.push_with_restart(
                        &packet.data,
                        packet.pts,
                        packet.restart_offset,
                    );
                    self.pending_gops.extend(units);
                }
                ElementaryKind::OtherAudio => {
                    self.keep_sound(&packet);
                }
                ElementaryKind::Audio => {
                    let number = self.keep_sound(&packet);
                    if packet.discontinuity {
                        self.adts.discard_pending();
                    }
                    if self.audio_start_pts.is_none() {
                        self.audio_start_pts = packet.pts;
                    }
                    // A programme that moves its sound to another elementary
                    // stream leaves the reader holding the start of a frame the
                    // old one was cut in the middle of. Joining that to the new
                    // stream's bytes makes one access unit belonging to neither:
                    // its header still walks, so nothing downstream drops it,
                    // and a browser's audio decoder refuses it outright rather
                    // than concealing it -- which ends playback. So the old
                    // stream is finished off before the new one begins.
                    if self.audio_pid.is_some_and(|pid| pid != packet.pid) {
                        let tail = self.adts.finish()?;
                        self.audio_clock_frames += tail.len() as u64;
                        self.pending_audio.extend(tail);
                        // The stream being joined carries the same moments as
                        // the one being left, and whichever of them are already
                        // on the track are not put there twice.
                        self.audio_realigning = true;
                    }
                    self.audio_pid = Some(packet.pid);
                    let mut frames = self.adts.push(&packet.data)?;
                    // The newest, not the first ever: it is what a fragment
                    // with no frames of its own is described by, and what the
                    // frame count of the next one is measured in.
                    if let Some(config) = frames.last().map(|frame| frame.config.clone()) {
                        self.audio_config = Some(config);
                    }
                    // The sample rate can change within a packet as well as
                    // between two, and each side of it is measured in its own
                    // access units: the packet's timestamp is for the first of
                    // them, and what follows is as far on as those before it
                    // are long.
                    let mut pts = packet.pts;
                    while let Some(rate) = frames.first().map(|first| first.config.sample_rate) {
                        let read = frames
                            .iter()
                            .take_while(|frame| frame.config.sample_rate == rate)
                            .count();
                        let rest = frames.split_off(read);
                        let unit = (AAC_FRAME_SAMPLES * TIMESCALE) as f64 / rate as f64;
                        self.conceal_audio_gap(pts, &mut frames);
                        if let Some(pts) = pts {
                            // What was put in front of the packet's own access
                            // units has no place in the source to be stamped
                            // with, and what was taken from there moves the
                            // rest along.
                            let filled = frames.len().saturating_sub(read);
                            let covered = read.saturating_sub(frames.len()) as u64;
                            let stamp = AacStamp {
                                pts,
                                packet: number,
                            };
                            stamp_frames(&mut frames[filled..], stamp, covered, unit);
                        }
                        self.pending_audio.extend(frames);
                        frames = rest;
                        let span = round_half_up(read as f64 * unit) as u64;
                        pts = pts.map(|pts| (pts + span) % PTS_MODULUS as u64);
                    }
                }
                ElementaryKind::PrivateStream1 | ElementaryKind::PrivateStream2 => {
                    out.push(Fragment::PrivateStream {
                        stream_id: if packet.kind == ElementaryKind::PrivateStream1 {
                            0xbd
                        } else {
                            0xbf
                        },
                        pid: packet.pid,
                        data: packet.data,
                        pts: packet.pts,
                    });
                }
            }
        }
        Ok(())
    }

    /// Fill a hole in the sound, so that what follows it stays where the source
    /// put it.
    ///
    /// The audio track is laid down access unit by access unit, so a frame the
    /// recording lost is not a hole in the track: everything after it moves up
    /// into the space, and the sound runs ahead of the picture by that much for
    /// the rest of the stream. A few frames are covered by repeating the one
    /// that follows them, which is less audible than a stutter of silence;
    /// anything longer is filled with silence outright.
    ///
    /// The picture is held over the same hole, so the two stay together --
    /// see [`Session::hold_over_hole`].
    fn conceal_audio_gap(&mut self, pts: Option<u64>, frames: &mut Vec<AacFrame>) {
        let Some(first) = frames.first().cloned() else {
            return;
        };
        let rate = first.config.sample_rate;
        let Some(pts) = pts else {
            if self.audio_clock_sample_rate != Some(rate) {
                // Counted from the first timestamp there is at this rate.
                self.audio_clock_start_pts = None;
                self.audio_clock_sample_rate = Some(rate);
            }
            self.audio_clock_frames += frames.len() as u64;
            return;
        };
        if self.audio_clock_sample_rate != Some(rate) || self.audio_clock_start_pts.is_none() {
            let reached = self.audio_clock_reached();
            self.audio_clock_start_pts = Some(pts);
            self.audio_clock_frames = 0;
            self.audio_clock_sample_rate = Some(rate);
            if let Some(reached) = reached {
                self.join_at_another_rate(reached, pts, rate);
            }
        }
        let mut elapsed =
            ticks_since(self.audio_clock_start_pts.unwrap() as i64, pts as i64) as i64;
        // The timestamp field wraps every 26.5 hours, so a distance measured
        // from a fixed point stops meaning anything at half of that: past it,
        // the reading is as likely to be a stream that has run round as one
        // that has run long. Count from here instead, which costs the fraction
        // of an access unit the count had accumulated and keeps a stream that
        // plays for days measurable.
        if elapsed > PTS_MODULUS / 2 {
            self.audio_clock_start_pts = Some(pts);
            self.audio_clock_frames = 0;
            elapsed = 0;
        }
        let expected = aac_frame_count_through_video_time(elapsed, rate).max(0) as u64;
        // Sound joined from another elementary stream opens wherever that
        // stream's own access units begin, which is before where the one being
        // left had reached: a switch takes effect at a PES boundary, and the
        // moments between it and there are on the track already. Laying them
        // down again would put the sound that much behind the picture and leave
        // it there, so what has been covered is dropped and the join lands on
        // the first access unit that has not.
        if self.audio_realigning {
            let over = self.audio_clock_frames.saturating_sub(expected) as usize;
            frames.drain(..over.min(frames.len()));
            // A packet with nothing left in it was covered in full, so the one
            // after it is measured the same way. Anything left is the join.
            self.audio_realigning = frames.is_empty();
            if frames.is_empty() {
                return;
            }
        }
        let missing = expected.saturating_sub(self.audio_clock_frames);
        let held = (missing * AAC_FRAME_SAMPLES * TIMESCALE / rate as u64) as i64;
        if missing <= MAX_CONCEALED_AUDIO_FRAMES {
            frames.splice(0..0, std::iter::repeat_n(first, missing as usize));
        } else if held <= MAX_HELD_TICKS {
            // Silence rather than a repeat: a stutter that long is worse than
            // nothing, and the picture is held still over the same stretch.
            // A configuration whose channel layout cannot be named leaves the
            // hole unfilled, since a decoder has room only for the elements it
            // was told to expect.
            if let Some(silence) = silent_frame(&first.config) {
                frames.splice(0..0, std::iter::repeat_n(silence, missing as usize));
            }
        } else {
            // A jump the video side leaves as a gap. Nothing fills it, so the
            // count is started again from here rather than staying short of
            // the clock for the rest of the stream, which would leave every
            // later hole looking like this one.
            self.audio_clock_start_pts = Some(pts);
            self.audio_clock_frames = 0;
        }
        self.audio_clock_frames += frames.len() as u64;
        if let Some(first) = frames.first_mut() {
            first.lag = std::mem::take(&mut self.audio_lag);
        }
    }

    /// The timestamp the sound read so far runs up to.
    fn audio_clock_reached(&self) -> Option<i64> {
        let rate = self.audio_clock_sample_rate?;
        let read = self.audio_clock_frames * AAC_FRAME_SAMPLES * TIMESCALE / rate as u64;
        // What was to come first was never kept, nor then the wait for it.
        let waited = self.audio_lag as i64;
        Some(self.audio_clock_start_pts? as i64 + read as i64 - waited)
    }

    /// Start counting sound at another sample rate, `pts` being where its first
    /// access unit is and `reached` where the sound before it ends.
    ///
    /// The two have no access units in common to count by, so the clock is set
    /// for what they overlap by to be dropped, or what is missing between them
    /// to be filled, in whole access units of the new rate. The part of one
    /// left over becomes the first one's [`AacFrame::lag`].
    fn join_at_another_rate(&mut self, reached: i64, pts: u64, rate: u32) {
        let ahead = signed_ticks_since(reached.rem_euclid(PTS_MODULUS), pts as i64);
        if ahead.abs() > MAX_HELD_TICKS {
            // A jump, which the picture has to say what becomes of.
            return;
        }
        let unit = (AAC_FRAME_SAMPLES * TIMESCALE) as f64 / rate as f64;
        if ahead < 0 {
            let behind = (-ahead - RATE_JOIN_SLACK_TICKS).max(0) as f64;
            let covered = (behind / unit).ceil();
            self.audio_clock_frames = covered as u64;
            self.audio_lag = (covered * unit + ahead as f64).max(0.0) as u32;
            self.audio_realigning = covered > 0.0;
        } else {
            let missing = (ahead as f64 / unit).floor();
            let filled = round_half_up(missing * unit) as i64;
            self.audio_clock_start_pts = Some((pts as i64 - filled).rem_euclid(PTS_MODULUS) as u64);
            self.audio_lag = (ahead - filled).max(0) as u32;
        }
    }

    /// Whether the fragment about to be emitted opens at an IDR. This includes
    /// periodic recovery in discard mode so the timeline and transcoder omit
    /// the same leading pictures.
    fn starts_at_idr(&self) -> bool {
        self.video.awaiting_random_access()
            || (self.open_gop_recovery == OpenGopRecovery::Discard && self.is_random_access_point())
    }

    /// Work out what one unit turns into, on whichever path this session is on.
    ///
    /// Nothing is decoded to get here, so this assumes every picture with a
    /// slice in it will convert. That is what the audio pairing below is
    /// measured against; a unit that turns out to hold a damaged picture is
    /// drawn again by [`Self::package`] once the transcoder has said so.
    fn plan_unit(&self, gop: &Mpeg2Gop, starts_at_idr: bool) -> Result<UnitPlan> {
        let mut timed = timed_mpeg2_unit(&gop.data, !starts_at_idr, &[], self.rff)?;
        // A seek, missing GOP, or timestamp jump resets the timing phase.
        // The ordinary hole handling accounts for any outstanding half field.
        if let (Some(pts), Some(expected)) = (gop.pts, self.expected_pts) {
            let difference = (pts as i64 - timed.source_offset - expected + PTS_MODULUS / 2)
                .rem_euclid(PTS_MODULUS)
                - PTS_MODULUS / 2;
            if difference.abs() > 2 {
                timed.retime(RffState::default());
            }
        }
        Ok(self.plan_from_timed(timed))
    }

    fn plan_from_timed(&self, mut timed: TimedUnit) -> UnitPlan {
        timed.unit.timeline.split_field_samples = self.video.split_field_samples();
        match self.video {
            VideoPipeline::Transcode(_) => UnitPlan::Transcode(timed),
            VideoPipeline::Passthrough { .. } => UnitPlan::Passthrough(timed),
        }
    }

    /// Notice a unit coded under something other than what the initialization
    /// segment describes, and arrange for it to be described afresh.
    ///
    /// A broadcast changes its frame size, its field coding or its aspect ratio
    /// between programmes, and Media Source Extensions takes a further
    /// initialization segment for exactly this: the fragments before it keep
    /// playing, and the ones after it are read against the new description. So
    /// the change costs a restart point and nothing else -- but the restart is
    /// not optional, because H.264 activates a sequence parameter set only at
    /// an IDR, and the MP4 sample entry is only reread at a segment boundary.
    ///
    /// This runs on the unit's bytes rather than on its plan because the plan
    /// is drawn for a unit that either does or does not open a random access
    /// point, and that is the question being answered here.
    fn note_description(&mut self, gop: &Mpeg2Gop) {
        let Some(description) = stream_sequence_description(&gop.data) else {
            // Nothing in the unit says what it is coded under, so nothing here
            // can say it differs. The parse behind the plan decides instead.
            return;
        };
        if self.described == Some(description) {
            return;
        }
        // The first unit of all has no description to differ from: it is
        // waiting for a random access point already, and asking for one again
        // would only mean the same thing.
        if self.described.is_some() {
            self.video.request_random_access();
        }
        self.describe_pending = true;
    }

    /// Notice sound coded under something other than what the initialization
    /// segment describes, and arrange for it to be described afresh.
    ///
    /// A broadcast switches between 5.1 and stereo at a programme boundary, and
    /// the segment carries the audio configuration in its `esds` just as it
    /// carries the picture in its `avcC`. The video's own description has not
    /// changed, so the parameter sets have to be asked for again rather than
    /// coming out of a change in them -- and the fragment they open is made a
    /// restart point, since that is where a decoder can be handed a new
    /// description with nothing of the old one still in flight.
    fn note_audio_description(&mut self) {
        let Some(config) = self.pending_audio.first().map(|frame| frame.config.clone()) else {
            return;
        };
        if self.described_audio.as_ref() == Some(&config) {
            return;
        }
        // Nothing has been described yet: the first fragment does that anyway.
        if self.described_audio.is_some() {
            self.video.request_random_access();
            self.video.describe_again();
        }
        self.describe_pending = true;
    }

    /// Where a unit's first display slot sits in the source's own timestamps.
    ///
    /// Not the timestamp the unit carries: that belongs to its first *coded*
    /// picture, which an open group displays after the pictures that lead it.
    fn unit_start_pts(gop: &Mpeg2Gop, plan: &UnitPlan) -> Option<i64> {
        Some(gop.pts? as i64 - plan.timed().source_offset)
    }

    /// Hold this unit's opening sample over whatever the source lost in front
    /// of it, so that nothing after the hole moves earlier than it belongs.
    ///
    /// Units are otherwise timed against each other and appended end to end, so
    /// a stretch the recording lost closes up: picture and sound keep playing,
    /// a fraction of a second early, and every fragment after it is early by
    /// the same amount. The captions do not move with them -- they carry the
    /// source's own timestamps -- so they drift by the length of the hole and
    /// stay drifted. Holding the opening sample over it puts everything back
    /// where the source had it.
    ///
    /// Only a unit that opens a random access point has a sample to hold with:
    /// the extra copy of its IDR, or its first picture on the passthrough path.
    /// So a hole asks for one, and a unit that cannot provide it -- one with no
    /// intra picture in it -- leaves the hole to the next, which measures it
    /// from the same place and finds it that much wider.
    ///
    /// A jump too long to sit through is left as a gap instead; see
    /// [`Session::open_a_gap`].
    fn hold_over_hole(&mut self, gop: &Mpeg2Gop, plan: &mut UnitPlan) -> Result<()> {
        let (Some(expected), Some(start)) = (self.expected_pts, Self::unit_start_pts(gop, plan))
        else {
            return Ok(());
        };
        // Signed, across the wrap: a unit that opens a little before the one
        // ahead of it ended is the ordinary case -- the sample held over a
        // random access point's leading slots is rounded up to a tick where
        // there are none -- and the difference has to come out negative rather
        // than as most of the 26.5 hours the field wraps in.
        let mut ahead = (start - expected).rem_euclid(PTS_MODULUS);
        if ahead > PTS_MODULUS / 2 {
            ahead -= PTS_MODULUS;
        }
        // Less than a picture is that rounding, or a source whose frame rate
        // does not divide evenly. Neither is a hole.
        if ahead < plan.timeline().sample_duration as i64 {
            return Ok(());
        }
        if ahead > MAX_HELD_TICKS {
            self.open_a_gap(ahead as u64, start);
            return Ok(());
        }
        if !self.starts_at_idr() {
            self.video.request_random_access();
            // The plan was drawn for a unit that continues the one before it,
            // and this one no longer does.
            let timed = timed_mpeg2_unit(&gop.data, false, &[], plan.timed().before)?;
            *plan = self.plan_from_timed(timed);
        }
        plan.timeline_mut().hold_ticks = ahead as u32;
        Ok(())
    }

    /// Move both tracks past a jump without filling it, leaving the gap in the
    /// presentation where the source has it.
    ///
    /// A jump this long is a join between two recordings rather than a hole in
    /// one, and holding a picture across it would make a viewer sit through the
    /// whole of it. Closing it up is not the answer either: that moves
    /// everything after it, and the captions -- which are placed by the source's
    /// own timestamps -- would never line up again. So the media keeps its
    /// positions and the gap stays visible in the buffered ranges, which is
    /// where whoever is driving playback can see it and move the playhead
    /// across. That decision needs to know where the viewer is, and this does
    /// not.
    fn open_a_gap(&mut self, gap: u64, start: i64) {
        self.video_presentation_start += gap;
        let newest = self.audio_config.as_ref().map(|config| config.sample_rate);
        if let Some(rate) = self.audio_track_rate.or(newest) {
            // The sound is laid down access unit by access unit, so its gap is
            // a count of the units that would have filled it.
            let frames = aac_frame_count_through_video_time(gap as i64, rate).max(0) as u64;
            self.audio_frames_emitted += frames;
        }
        // Taken account of, so a second look at the same unit -- which happens
        // whenever this one is waiting for its sound -- does not take it again.
        self.expected_pts = Some(start);
    }

    /// How many of the frames waiting were coded under the configuration the
    /// first of them was, which is as far as one fragment can reach.
    fn frames_under_one_configuration(&self, take: usize) -> usize {
        let Some(first) = self.pending_audio.first() else {
            return take;
        };
        // One that has to wait for its place opens a fragment too, since what a
        // fragment holds follows on without a break.
        self.pending_audio
            .iter()
            .take(take)
            .enumerate()
            .position(|(at, frame)| frame.config != first.config || (at > 0 && frame.lag > 0))
            .unwrap_or(take)
    }

    fn is_random_access_point(&self) -> bool {
        self.gops_emitted > 0
            && ((self.recovery_point_gop_interval != 0
                && self.gops_emitted % self.recovery_point_gop_interval == 0)
                || self.media_bytes_since_random_access >= MAX_RECOVERY_BYTES)
    }

    fn flush_pending(&mut self, final_flush: bool, out: &mut Vec<Fragment>) -> Result<()> {
        while let Some(ready) = self.take_ready(final_flush)? {
            self.finish_gop(ready, None, out)?;
        }
        Ok(())
    }

    /// Take the next unit that can go out, with the audio that belongs beside
    /// it, or nothing when it is still waiting on either.
    ///
    /// Everything that decides whether a unit goes happens here, and nothing
    /// that decides it happens after: what comes back is committed to, and the
    /// only thing left is to convert its video and package it.
    fn take_ready(&mut self, final_flush: bool) -> Result<Option<Ready>> {
        // Only under TimeZero::FirstVideoPicture. The default origin comes from
        // the first unit, so skipping units there would move it. Under that
        // option a unit with no intra picture cannot be decoded at all, and the
        // transcoder would emit nothing for it; placing the timeline on it would
        // give the picture that follows a start it does not have. A pending unit
        // is already whole, so this needs no unit after it.
        while self.time_zero == TimeZero::FirstVideoPicture
            && !self.timelines_aligned
            && self
                .pending_gops
                .first()
                .is_some_and(|gop| !holds_intra_picture(&gop.data))
        {
            self.pending_gops.remove(0);
        }
        if !self.demuxer.has_aac_audio() {
            if self.pending_gops.is_empty() {
                return Ok(None);
            }
            let gop = self.pending_gops.remove(0);
            self.note_description(&gop);
            let mut plan = self.plan_unit(&gop, self.starts_at_idr())?;
            self.hold_over_hole(&gop, &mut plan)?;
            return Ok(Some(self.commit(gop, Vec::new(), plan)));
        }
        // Keep one GOP pending so all AAC packets up to the next GOP boundary
        // can share the same moof. MSE implementations then see both trafs per
        // fragment.
        let keep = usize::from(!final_flush);
        if self.pending_gops.len() <= keep {
            return Ok(None);
        }
        let Some(config) = self.audio_config.clone() else {
            return Ok(None);
        };
        if !final_flush && self.pending_audio.is_empty() {
            return Ok(None);
        }
        let gop = self.pending_gops[0].clone();
        // Before the plan, because a unit the fragments so far do not describe
        // has to open at a random access point and the plan is drawn knowing
        // whether it does. The sound is asked the same question: an
        // initialization segment describes both tracks, so either of them
        // changing calls for a new one.
        self.note_description(&gop);
        self.note_audio_description();
        let mut plan = self.plan_unit(&gop, self.starts_at_idr())?;
        // Before the audio is measured against the video, since a hole held
        // over is part of what the fragment spans and so of what it carries.
        self.hold_over_hole(&gop, &mut plan)?;
        let starts_at_idr = self.starts_at_idr();
        self.align_timelines(&gop, &mut plan);
        // Frames the origin has already passed are not on the timeline, so they
        // go before anything is counted. A few may still be on their way in.
        let before = (self.audio_frames_before_origin as usize).min(self.pending_audio.len());
        self.pending_audio.drain(..before);
        self.audio_frames_before_origin -= before as u64;
        if !final_flush && self.audio_frames_before_origin > 0 {
            return Ok(None);
        }
        self.count_in_next_rate();
        let rate = self.audio_track_rate.unwrap_or(config.sample_rate);
        let video_duration = mpeg2_fragment_duration(plan.timeline(), plan.lead_in(starts_at_idr));
        // Audio is measured from where the audio track itself starts, not
        // from where the video does.
        let through = (self.video_presentation_start + video_duration) as i64
            - self.audio_origin_ticks as i64;
        let desired = aac_frame_count_through_video_time(through, rate);
        let wanted = (desired - self.audio_frames_emitted as i64).max(0) as usize;
        if !final_flush && self.pending_audio.len() < wanted {
            return Ok(None);
        }
        self.pending_gops.remove(0);
        // The last fragment takes whatever audio is left, since nothing
        // follows it to carry the remainder.
        let take = if final_flush && self.pending_gops.is_empty() {
            self.pending_audio.len()
        } else {
            wanted.min(self.pending_audio.len())
        };
        // A fragment's sound is described by the initialization segment in
        // front of it, so it holds one configuration. The frames past a change
        // wait for the fragment that describes them, and the count they are
        // short by is asked for again as soon as the next one is measured.
        let take = self.frames_under_one_configuration(take);
        let frames: Vec<AacFrame> = self.pending_audio.drain(..take).collect();
        Ok(Some(self.commit(gop, frames, plan)))
    }

    /// Settle what a unit that is going out will be: whether it carries a
    /// restart point, and so what its plan is.
    fn commit(&mut self, gop: Mpeg2Gop, audio: Vec<AacFrame>, plan: UnitPlan) -> Ready {
        if self.is_random_access_point() {
            match self.open_gop_recovery {
                OpenGopRecovery::Idr | OpenGopRecovery::RecoveryPoint => {
                    self.video.request_recovery_point();
                }
                OpenGopRecovery::Discard => self.video.request_random_access(),
            }
        }
        let starts_at_idr = self.video.awaiting_random_access();
        Ready {
            gop,
            audio,
            plan,
            starts_at_idr,
        }
    }

    /// Put the two tracks on one timeline, using the timestamps the transport
    /// stream gives them.
    ///
    /// Video and audio in a broadcast stream do not start at the same PTS -- a
    /// few hundred milliseconds apart is normal -- so starting both tracks at
    /// zero shifts the audio by exactly that difference. Both are instead
    /// placed at their real distance from the origin, which for a session that
    /// picks its own is whichever track starts first, and for an anchored one
    /// is the timestamp the caller named.
    fn align_timelines(&mut self, gop: &Mpeg2Gop, plan: &mut UnitPlan) {
        let timeline = plan.timeline();
        if self.timelines_aligned {
            return;
        }
        // Once a fragment has gone out the origin is fixed, whether or not the
        // timestamps to choose it ever arrived; moving it later would tear the
        // timeline in two.
        if self.initialized {
            self.timelines_aligned = true;
            return;
        }
        let Some(video_pts) = gop.pts else {
            return;
        };
        // A GOP's timestamp belongs to its I picture, which is coded first but
        // displayed after the B pictures that lead the group. This only ever
        // runs on the opening fragment, where those pictures are missing and
        // the IDR covers their display slots, so the presentation still starts
        // where they would.
        let video_start = video_pts as i64 - plan.timed().source_offset;
        let origin = match self.timeline_origin {
            Some(origin) => origin,
            None => {
                let chosen = match (self.time_zero, self.audio_start_pts) {
                    // The origin is the video's own timestamp, so it does not
                    // need the sound. The sound still has to be named before
                    // the timelines are aligned, because it is placed from here.
                    (TimeZero::FirstVideoPicture, None) if self.demuxer.has_aac_audio() => return,
                    // The first video packet in the file, which need not be
                    // decodable: a picture the transcoder cannot start from
                    // still sits on the source's clock where the file begins.
                    (TimeZero::FirstVideoPicture, _) => match self.first_video_pts {
                        Some(pts) => pts as i64,
                        None => return,
                    },
                    // Leave room for the sequence's decode lead, including
                    // the three-field pictures soft telecine can carry.
                    (TimeZero::Preroll, Some(audio_pts)) => (video_start
                        - timeline.decode_lead.max(timeline.sample_duration) as i64)
                        .min(audio_pts as i64),
                    // A stream with no audio track leaves the same room
                    // before its video: starting on the
                    // video leaves the decode lead nowhere to go, and the
                    // opening fragment's decode timeline is clamped to zero and
                    // runs a frame into the one after it. One that has yet to
                    // name its audio waits, because the origin cannot be moved
                    // afterwards.
                    (TimeZero::Preroll, None) if self.demuxer.has_aac_audio() => return,
                    (TimeZero::Preroll, None) => {
                        video_start - timeline.decode_lead.max(timeline.sample_duration) as i64
                    }
                };
                self.timeline_origin = Some(chosen);
                chosen
            }
        };
        self.timelines_aligned = true;
        // A unit that opens before the zero -- an open group's leading pictures
        // lie earlier than the first packet, and the transcoder cannot show
        // them -- has its opening slots shortened to start at the zero. Left
        // alone, the difference would be taken modulo the 33-bit clock and the
        // whole unit would land some 26 hours later. The origin may also lie
        // across the wrap from the unit: a seek reopens the file with the
        // origin the first session fixed, so the distance is signed, and a
        // unit after the wrap is after an origin before it.
        let ahead = signed_ticks_since(origin, video_start);
        if ahead < 0 {
            plan.timeline_mut().lead_clip = (-ahead) as u32;
        }
        self.video_presentation_start = ahead.max(0) as u64;
        if let Some(audio_pts) = self.audio_start_pts {
            self.place_audio(origin, audio_pts);
        }
    }

    /// Put the sound's start on the timeline, from `origin`.
    ///
    /// Sound that begins after the origin is placed as it always was. Sound
    /// that begins before it is not placed at all: the frames up to the origin
    /// are dropped, so the first one kept starts at or after it. A gap longer
    /// than [`MAX_HELD_TICKS`] is taken for a stray timestamp rather than sound
    /// that began early, because one would otherwise drop seconds of the track
    /// to bring it to the picture. Whether the sound began before the origin is
    /// read across the 33-bit wrap, so the two may lie either side of it.
    fn place_audio(&mut self, origin: i64, audio_pts: u64) {
        let behind = -signed_ticks_since(origin, audio_pts as i64);
        let rate = self
            .audio_config
            .as_ref()
            .map_or(0, |config| config.sample_rate);
        if behind <= 0 {
            self.audio_origin_ticks = ticks_since(origin, audio_pts as i64);
        } else if behind > MAX_HELD_TICKS || rate == 0 {
            self.audio_origin_ticks = 0;
        } else {
            // An access unit is 1024 samples, so `frames` of them span
            // `frames * 1024 * 90000 / rate` ticks. Working in whole units
            // until the division keeps each frame's start exact.
            let unit = u128::from(AAC_FRAME_SAMPLES) * u128::from(TIMESCALE);
            let rate = u128::from(rate);
            let behind = behind as u128;
            let frames = (behind * rate).div_ceil(unit);
            // The first frame kept starts `frames` frames after the sound's
            // own start, which is `behind` before the origin. Taken from that
            // distance rather than from the two timestamps, which may lie
            // either side of the wrap.
            let span = (frames * unit).div_ceil(rate);
            self.audio_frames_before_origin = frames as u64;
            self.audio_origin_ticks = (span - behind) as u64;
        }
    }

    /// Take up the sample rate of the sound that goes out next.
    ///
    /// The track is counted in access units, which last as long as their sample
    /// rate says. So a count that goes on across a change of it would put
    /// everything after it as far out as what came before is long. The count
    /// starts again instead, from the time the old one had reached.
    fn count_in_next_rate(&mut self) {
        let Some(next) = self.pending_audio.first_mut() else {
            return;
        };
        let rate = next.config.sample_rate;
        let lag = std::mem::take(&mut next.lag);
        if lag > 0 || self.audio_track_rate.is_some_and(|last| last != rate) {
            self.audio_origin_ticks = self.audio_track_ticks() + lag as u64;
            self.audio_frames_emitted = 0;
            // Places on the track are counts too, and those were in the old one.
            self.anchors.clear();
        }
        self.audio_track_rate = Some(rate);
    }

    /// Where the sound that has gone out ends on the shared timeline.
    fn audio_track_ticks(&self) -> u64 {
        let Some(rate) = self.audio_track_rate else {
            return self.audio_origin_ticks;
        };
        let samples = (self.audio_frames_emitted * AAC_FRAME_SAMPLES * TIMESCALE) as f64;
        self.audio_origin_ticks + round_half_up(samples / rate as f64) as u64
    }

    /// Decode time of the next audio sample, in the audio track's own timescale.
    fn audio_base_decode_time(&self, rate: u32) -> u64 {
        if self.audio_track_rate.is_some_and(|last| last != rate) {
            // A fragment with no sound in it, described by what follows it.
            let ticks = self.audio_track_ticks() as f64;
            return round_half_up(ticks * rate as f64 / TIMESCALE as f64) as u64;
        }
        self.audio_decode_time_at(self.audio_frames_emitted, rate)
    }

    /// The same for any access unit of the track.
    fn audio_decode_time_at(&self, index: u64, rate: u32) -> u64 {
        let origin =
            round_half_up((self.audio_origin_ticks * rate as u64) as f64 / TIMESCALE as f64);
        origin as u64 + index * AAC_FRAME_SAMPLES
    }

    /// Package a committed unit and hand its fragment out.
    ///
    /// `h264` is the video already converted, for a caller that converted it
    /// somewhere else; `None` converts it here.
    fn finish_gop(
        &mut self,
        ready: Ready,
        h264: Option<TranscodeResult>,
        out: &mut Vec<Fragment>,
    ) -> Result<()> {
        let Ready {
            gop,
            audio: audio_frames,
            mut plan,
            starts_at_idr,
        } = ready;
        let gop = &gop;
        // Aligning can still move the origin, so read the start after it.
        self.align_timelines(gop, &mut plan);
        let start = self.video_presentation_start as f64 / TIMESCALE as f64;
        let first_time = plan.timeline().first_presentation_time();
        let mut scans: Vec<VideoScan> = (0..plan.timeline().presentation_indices.len())
            .map(|index| {
                let scan = plan.timeline().sample_scans[index];
                VideoScan {
                    start: start
                        + (plan.timeline().presentation_times[index] - first_time) as f64
                            / TIMESCALE as f64,
                    scan,
                }
            })
            .collect();
        scans.sort_by(|a, b| a.start.total_cmp(&b.start));
        scans.dedup_by(|next, previous| next.scan == previous.scan);

        let config = audio_frames
            .first()
            .map(|frame| frame.config.clone())
            .or_else(|| self.audio_config.clone());
        let audio_track = config.as_ref().map(|config| Fmp4AudioSamples {
            config: config.clone(),
            samples: audio_frames
                .iter()
                .map(|frame| frame.data.clone())
                .collect(),
            base_decode_time: self.audio_base_decode_time(config.sample_rate),
        });
        let (fragment, recovery_point) = self.package(
            gop,
            &plan,
            starts_at_idr,
            config.as_ref().filter(|_| !self.sound_apart),
            audio_track.as_ref().filter(|_| !self.sound_apart),
            h264,
        )?;
        let sound = audio_track
            .filter(|track| self.sound_apart && !track.samples.is_empty())
            .map(|track| make_sound_media_segment(&track, self.sequence_number));
        // A unit that yielded no picture, with no audio to carry alongside it,
        // makes a moof describing no samples of anything. A recording cut mid
        // group ends with one, and there is nothing in it for a SourceBuffer to
        // play. The transcoder has already seen it, which is what the unit was
        // worth.
        if fragment.sample_count == 0 && audio_frames.is_empty() {
            return Ok(());
        }
        self.sequence_number += 1;
        self.video_presentation_start += fragment.duration;
        // Where the unit after this one is expected to open, read from this
        // one's own timestamp rather than accumulated, so that the presentation
        // and the source cannot creep apart. The hold at the front covered the
        // hole in front of this unit and is not part of what it spans.
        let hold = plan.timeline().hold_ticks as u64;
        // A clipped lead is not in the fragment, but the source time it
        // covered is part of what this unit spans.
        let clip = plan.timeline().lead_clip as u64;
        if let Some(start) = Self::unit_start_pts(gop, &plan) {
            self.expected_pts =
                Some(start + fragment.duration.saturating_sub(hold).saturating_add(clip) as i64);
        }
        self.rff = plan.timed().after;
        for (at, frame) in audio_frames.iter().enumerate() {
            self.note_anchor((self.audio_frames_emitted + at as u64) as i64, frame);
        }
        self.audio_frames_emitted += audio_frames.len() as u64;
        self.gops_emitted += 1;

        // Whichever path made the fragment describes it exactly when the
        // pictures in it are the first coded under their description, which is
        // the fragment a `SourceBuffer` has to be given one for.
        if !fragment.init_segment.is_empty() {
            let description = stream_sequence_description(&gop.data);
            self.initialized = true;
            self.describe_pending = false;
            self.described = description;
            let sound = config.as_ref().filter(|_| self.sound_apart).map(sound_init);
            self.described_audio = config;
            out.push(Fragment::Init {
                data: fragment.init_segment,
                mime_codec: fragment.mime_codec,
                width: description.map_or(0, |description| description.width),
                height: description.map_or(0, |description| description.height),
                sound,
            });
        }
        let random_access = starts_at_idr || recovery_point;
        if random_access {
            self.media_bytes_since_random_access = fragment.media_segment.len();
        } else {
            self.media_bytes_since_random_access = self
                .media_bytes_since_random_access
                .saturating_add(fragment.media_segment.len());
        }
        // A segment of no samples is not something to append, and the sound that
        // would have been beside it is somewhere else.
        let data = if self.sound_apart && fragment.sample_count == 0 {
            Vec::new()
        } else {
            fragment.media_segment
        };
        out.push(Fragment::Media {
            data,
            start,
            random_access,
            restart_offset: gop.restart_offset,
            video_samples: fragment.sample_count,
            audio_samples: audio_frames.len(),
            scans,
            sound,
        });
        Ok(())
    }

    /// Turn one unit into a fragment, by whichever path this session is on,
    /// and say whether a decoder can be started on it.
    fn package(
        &mut self,
        gop: &Mpeg2Gop,
        plan: &UnitPlan,
        starts_at_idr: bool,
        audio: Option<&AacConfig>,
        audio_track: Option<&Fmp4AudioSamples>,
        converted: Option<TranscodeResult>,
    ) -> Result<(Fmp4Fragment, bool)> {
        match (&mut self.video, plan) {
            (VideoPipeline::Transcode(transcoder), UnitPlan::Transcode(timed)) => {
                let timeline = &timed.unit.timeline;
                let h264 = match converted {
                    Some(h264) => h264,
                    None => transcoder.push(&gop.data)?,
                };
                // The plan reached this unit without decoding a slice, so it
                // reserved a sample for every picture that had one. A picture
                // that then would not decode leaves a sample with no access
                // unit behind it, and only the transcoder can say which. Draw
                // the unit again knowing that, which is the one case where the
                // timeline is worth walking twice.
                let redrawn = if h264.undecodable.iter().any(|&damaged| damaged) {
                    let mut redrawn = timed_mpeg2_unit(
                        &gop.data,
                        !starts_at_idr,
                        &h264.undecodable,
                        timed.before,
                    )?;
                    redrawn.unit.timeline.split_field_samples = timeline.split_field_samples;
                    redrawn.unit.timeline.hold_ticks = timeline.hold_ticks;
                    redrawn.unit.timeline.lead_clip = timeline.lead_clip;
                    Some(redrawn)
                } else {
                    None
                };
                let timeline = match &redrawn {
                    Some(redrawn) => &redrawn.unit.timeline,
                    None => timeline,
                };
                let fragment = h264_gop_to_fmp4(
                    &h264.bitstream,
                    timeline,
                    self.sequence_number,
                    self.video_presentation_start,
                    audio,
                    audio_track,
                )?;
                Ok((fragment, h264.recovery_point))
            }
            (
                VideoPipeline::Passthrough {
                    awaiting_intra,
                    recovery_pending,
                    ..
                },
                UnitPlan::Passthrough(timed),
            ) => {
                let unit = &timed.unit;
                // A unit yields samples only once a picture a decoder can
                // begin at has arrived, which is what this was waiting for.
                *awaiting_intra &= unit.samples.is_empty();
                // An MPEG-2 intra picture needs nothing coded around it to be
                // a recovery point, so a restart is due exactly when one was
                // asked for and the unit opens with one.
                let opens_at_intra = unit.samples.first().is_some_and(|sample| sample.sync);
                let recovery_point = *recovery_pending && opens_at_intra;
                *recovery_pending &= !recovery_point;
                let fragment = mpeg2_gop_to_fmp4(
                    &gop.data,
                    unit,
                    self.sequence_number,
                    self.video_presentation_start,
                    plan.lead_in(starts_at_idr),
                    starts_at_idr || recovery_point,
                    // Every unit opens with a sequence header, so unlike the
                    // transcoded path nothing in the unit itself says which one
                    // the initialization segment should be built from.
                    self.describe_pending,
                    audio,
                    audio_track,
                )?;
                Ok((fragment, recovery_point))
            }
            // The pipeline is chosen once, at construction, and the plan is
            // made by it.
            _ => unreachable!("the unit plan matches the pipeline that made it"),
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new(TranscodeOptions::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_is_due_at_the_gop_or_media_byte_limit() {
        let mut session = Session::default();
        session.gops_emitted = 1;
        session.media_bytes_since_random_access = MAX_RECOVERY_BYTES - 1;
        assert!(!session.is_random_access_point());

        session.media_bytes_since_random_access = MAX_RECOVERY_BYTES;
        assert!(session.is_random_access_point());

        session.media_bytes_since_random_access = 0;
        session.gops_emitted = session.recovery_point_gop_interval;
        assert!(session.is_random_access_point());
    }
}
