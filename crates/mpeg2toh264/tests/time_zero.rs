//! Where a session puts time zero: at the first video picture, or ahead of
//! whichever of the video and the sound comes first.

mod support;

use std::collections::HashMap;

use mpeg2toh264::{Fragment, Session, TimeZero, TranscodeOptions};
use support::{
    adts_stream, mux_transport_stream, read_fixture, PesUnit, AUDIO_PID, STREAM_TYPE_AAC_ADTS,
    STREAM_TYPE_MPEG2_VIDEO, VIDEO_PID,
};

/// Ticks of one picture of the fixture, at 25 Hz.
const FRAME_TICKS: i64 = 3_600;

/// Ticks of one copy of the fixture: fifteen pictures at 25 Hz.
const GOP_TICKS: u64 = 15 * FRAME_TICKS as u64;

/// PES timestamp of the first picture.
const VIDEO_START: u64 = 900_000;

/// How far the sound starts before the picture: half a second, as a broadcast's
/// sound can.
const SOUND_LEAD: u64 = 45_000;

/// Access units in one copy of the sound, which covers the copy's pictures.
const AUDIO_FRAMES_PER_COPY: usize = 28;

/// The PES timestamp field is 33 bits wide.
const PTS_CLOCK: u64 = 1 << 33;

/// A stream whose sound starts before its picture, with the program map
/// repeated per copy so a session can open anywhere.
fn leading_sound_stream(copies: usize) -> Vec<u8> {
    leading_sound_stream_from(VIDEO_START, copies)
}

/// [`leading_sound_stream`] with the first picture at `video_start` on the
/// 33-bit clock. The timestamps wrap with it, so a stream can open just before
/// or just after the clock comes round to zero.
fn leading_sound_stream_from(video_start: u64, copies: usize) -> Vec<u8> {
    let video = read_fixture("ibbp.m2v");
    let audio = adts_stream(AUDIO_FRAMES_PER_COPY, 3, 2);
    let streams = [
        (VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO),
        (AUDIO_PID, STREAM_TYPE_AAC_ADTS),
    ];
    let mut continuity = HashMap::new();
    let mut out = Vec::new();
    for copy in 0..copies as u64 {
        let units = [
            PesUnit {
                pid: VIDEO_PID,
                stream_id: 0xe0,
                payload: &video,
                pts: Some((video_start + copy * GOP_TICKS) % PTS_CLOCK),
            },
            PesUnit {
                pid: AUDIO_PID,
                stream_id: 0xc0,
                payload: &audio,
                pts: Some((video_start + PTS_CLOCK - SOUND_LEAD + copy * GOP_TICKS) % PTS_CLOCK),
            },
        ];
        out.extend_from_slice(&mux_transport_stream(&streams, &units, &mut continuity));
    }
    out
}

fn run(stream: &[u8], zero: TimeZero) -> Vec<Fragment> {
    let mut session =
        Session::for_service(TranscodeOptions::default(), None, None).with_time_zero(zero);
    let mut fragments = Vec::new();
    for chunk in stream.chunks(64 * 1024) {
        fragments.extend(session.push(chunk).expect("push succeeds"));
    }
    fragments.extend(session.finish().expect("finish succeeds"));
    fragments
}

/// The boxes directly inside `data`, as their type and body.
fn children(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        out.push((kind, &data[at + 8..at + size]));
        at += size;
    }
    out
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
    children(data)
        .into_iter()
        .find(|(name, _)| name == kind)
        .map(|(_, body)| body)
        .expect("the box is there")
}

/// One sample of a `trun`. The composition offset is signed, as version 1 of
/// `trun` makes it, and is zero where the run carries none.
struct Sample {
    dts: u64,
    duration: u32,
    size: u32,
    offset: i64,
}

/// Per track of one fragment: the base decode time and the samples.
struct Track {
    id: u32,
    base: u64,
    samples: Vec<Sample>,
}

fn tracks(fragment: &[u8]) -> Vec<Track> {
    let mut out = Vec::new();
    for traf in children(child(fragment, b"moof")) {
        if &traf.0 != b"traf" {
            continue;
        }
        let parts = children(traf.1);
        let tfhd = parts.iter().find(|p| &p.0 == b"tfhd").unwrap().1;
        let id = u32::from_be_bytes(tfhd[4..8].try_into().unwrap());
        let tfdt = parts.iter().find(|p| &p.0 == b"tfdt").unwrap().1;
        let base = u64::from_be_bytes(tfdt[4..12].try_into().unwrap());
        let trun = parts.iter().find(|p| &p.0 == b"trun").unwrap().1;
        let count = u32::from_be_bytes(trun[4..8].try_into().unwrap()) as usize;
        // trun's flags are three bytes after the version. Each field a sample
        // has is four bytes, in the order duration, size, flags, composition.
        let flags = u32::from_be_bytes([0, trun[1], trun[2], trun[3]]);
        let fields = [0x100, 0x200, 0x400, 0x800].map(|bit| flags & bit != 0);
        let stride = 4 * fields.iter().filter(|&&present| present).count();
        let word = |at: usize| u32::from_be_bytes(trun[at..at + 4].try_into().unwrap());
        let mut dts = base;
        let mut samples = Vec::new();
        for index in 0..count {
            let mut at = 12 + index * stride;
            let mut next = || {
                let value = word(at);
                at += 4;
                value
            };
            let duration = if fields[0] { next() } else { 0 };
            let size = if fields[1] { next() } else { 0 };
            if fields[2] {
                next();
            }
            let offset = if fields[3] { next() as i32 as i64 } else { 0 };
            samples.push(Sample {
                dts,
                duration,
                size,
                offset,
            });
            dts += u64::from(duration);
        }
        out.push(Track { id, base, samples });
    }
    out
}

/// Presentation times of every video sample, in ticks, in the order they were
/// sent. The one-tick sample that opens a unit is not a picture and is left
/// out.
fn video_presentations(fragments: &[Fragment]) -> Vec<i64> {
    let mut out = Vec::new();
    for fragment in fragments {
        let Fragment::Media { data, .. } = fragment else {
            continue;
        };
        for track in tracks(data).into_iter().filter(|t| t.id == 1) {
            for sample in track.samples {
                if sample.duration > 1 {
                    out.push(sample.dts as i64 + sample.offset);
                }
            }
        }
    }
    out
}

fn media_starts(fragments: &[Fragment]) -> Vec<f64> {
    fragments
        .iter()
        .filter_map(|f| match f {
            Fragment::Media { start, .. } => Some(*start),
            _ => None,
        })
        .collect()
}

#[test]
fn the_opening_picture_is_at_zero_when_the_sound_leads() {
    let stream = leading_sound_stream(3);
    let fragments = run(&stream, TimeZero::FirstVideoPicture);

    assert_eq!(media_starts(&fragments)[0], 0.0);
    let first = &tracks(child_media(&fragments))[0];
    assert_eq!(first.id, 1, "the video track is the first in the fragment");
    assert_eq!(first.base, 0, "the opening decode timeline starts at zero");

    // The one-tick IDR clone holds the first tick of the unit, so the first
    // picture itself starts a tick after zero, as it does on the preroll
    // timeline relative to its own origin.
    let presented = video_presentations(&fragments);
    assert!(
        presented[0] <= 1,
        "the first picture is displayed at zero: {}",
        presented[0]
    );
    assert!(
        presented.iter().all(|&pts| pts >= 0),
        "no picture is displayed before zero: {:?}",
        &presented[..presented.len().min(4)]
    );
}

#[test]
fn the_pictures_keep_their_spacing_from_the_opening_one() {
    let stream = leading_sound_stream(3);
    let zeroed = video_presentations(&run(&stream, TimeZero::FirstVideoPicture));
    let preroll = video_presentations(&run(&stream, TimeZero::Preroll));

    // The same pictures, moved by one constant: the origin moves from the sound
    // to the picture, so every picture moves by the sound's lead.
    assert_eq!(zeroed.len(), preroll.len());
    for (index, (&zero, &pre)) in zeroed.iter().zip(&preroll).enumerate() {
        assert_eq!(
            pre - zero,
            SOUND_LEAD as i64,
            "picture {index} moved by a different amount"
        );
    }
}

fn child_media(fragments: &[Fragment]) -> &[u8] {
    fragments
        .iter()
        .find_map(|f| match f {
            Fragment::Media { data, .. } => Some(&data[..]),
            _ => None,
        })
        .expect("a media fragment")
}

#[test]
fn sound_that_began_before_the_origin_starts_at_the_first_frame_after_it() {
    let stream = leading_sound_stream(3);
    let fragments = run(&stream, TimeZero::FirstVideoPicture);
    let audio = tracks(child_media(&fragments))
        .into_iter()
        .find(|t| t.id == 2)
        .expect("the first fragment carries sound");

    // Frames of 1024 samples at 48 kHz are 21.33 ms, so the 500 ms of lead is
    // 23.4 frames: the first 24 start before zero and go. The 25th starts
    // 1080 ticks after zero, which is 576 samples.
    assert_eq!(audio.base, 576);
    // The frames are sized by their index (see `adts_stream`), so the first
    // one sent is frame 24, not frame 0.
    assert_eq!(audio.samples[0].size, 32 + 24 % 17);
}

#[test]
fn without_the_option_time_zero_stays_ahead_of_the_sound() {
    let stream = leading_sound_stream(3);
    let fragments = run(&stream, TimeZero::Preroll);
    // The sound's start, not the picture's, is the origin.
    assert_eq!(media_starts(&fragments)[0], SOUND_LEAD as f64 / 90_000.0);
}

#[test]
fn a_first_sound_packet_far_older_than_the_picture_is_taken_as_stray_not_dropped() {
    // The sound's first packet carries a timestamp 40 s before the picture, which is
    // beyond what a session will hold sound over. The rest of the sound is where it
    // belongs. The first frame has to be kept, not dropped to meet the picture.
    let video = read_fixture("ibbp.m2v");
    let audio = adts_stream(AUDIO_FRAMES_PER_COPY, 3, 2);
    let streams = [
        (VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO),
        (AUDIO_PID, STREAM_TYPE_AAC_ADTS),
    ];
    let mut continuity = HashMap::new();
    let mut stream = Vec::new();
    // Late enough in the clock for a timestamp 40 s earlier to be a real one.
    const PICTURE: u64 = VIDEO_START + 50 * 90_000;
    for copy in 0..3u64 {
        let stray = if copy == 0 {
            PICTURE - 40 * 90_000
        } else {
            PICTURE - SOUND_LEAD + copy * GOP_TICKS
        };
        let units = [
            PesUnit {
                pid: VIDEO_PID,
                stream_id: 0xe0,
                payload: &video,
                pts: Some(PICTURE + copy * GOP_TICKS),
            },
            PesUnit {
                pid: AUDIO_PID,
                stream_id: 0xc0,
                payload: &audio,
                pts: Some(stray),
            },
        ];
        stream.extend_from_slice(&mux_transport_stream(&streams, &units, &mut continuity));
    }
    let fragments = run(&stream, TimeZero::FirstVideoPicture);

    let sound = tracks(child_media(&fragments))
        .into_iter()
        .find(|t| t.id == 2)
        .expect("the first fragment carries sound");
    assert_eq!(
        sound.base, 0,
        "the sound starts at zero rather than 40 s early"
    );
    assert_eq!(
        sound.samples[0].size, 32,
        "the first frame of the sound is kept"
    );
}

/// Byte offsets of the picture start codes in an MPEG-2 elementary stream.
fn picture_starts(es: &[u8]) -> Vec<usize> {
    es.windows(4)
        .enumerate()
        .filter(|(_, window)| *window == [0, 0, 1, 0])
        .map(|(at, _)| at)
        .collect()
}

/// One group of pictures of `es`, as packets of one picture each, the way a
/// broadcast carries them. The first packet holds the sequence header, the group
/// header and the intra picture, and its timestamp is `origin`. Every other
/// picture is stamped from its temporal reference, so a B picture that displays
/// before the intra picture gets a timestamp before `origin`.
fn group_as_packets(es: &[u8], group: usize, origin: u64) -> Vec<(Vec<u8>, u64)> {
    let groups: Vec<usize> = es
        .windows(4)
        .enumerate()
        .filter(|(_, window)| *window == [0, 0, 1, 0xb8])
        .map(|(at, _)| at)
        .collect();
    let sequence_header = &es[..groups[0]];
    let bytes = &es[groups[group]..groups.get(group + 1).copied().unwrap_or(es.len())];
    let pictures = picture_starts(bytes);
    let reference = |at: usize| (i64::from(bytes[at + 4]) << 2) | (i64::from(bytes[at + 5]) >> 6);
    let anchor = reference(pictures[0]);
    let mut out = Vec::new();
    for (index, &at) in pictures.iter().enumerate() {
        let stop = pictures.get(index + 1).copied().unwrap_or(bytes.len());
        let mut payload = Vec::new();
        if index == 0 {
            payload.extend_from_slice(sequence_header);
            payload.extend_from_slice(&bytes[..at]);
        }
        payload.extend_from_slice(&bytes[at..stop]);
        let pts = origin as i64 + (reference(at) - anchor) * FRAME_TICKS;
        out.push((payload, pts as u64));
    }
    out
}

/// Presentation time of every video sample on the timeline the fragments carry
/// (their `tfdt` base decode times plus composition offsets), in ticks. The
/// one-tick clone that opens a unit is left out.
fn absolute_presentations(fragments: &[Fragment]) -> Vec<i64> {
    let mut out = Vec::new();
    for fragment in fragments {
        let Fragment::Media { data, .. } = fragment else {
            continue;
        };
        for track in tracks(data).into_iter().filter(|t| t.id == 1) {
            for sample in track.samples {
                if sample.duration > 1 {
                    out.push(sample.dts as i64 + sample.offset);
                }
            }
        }
    }
    out
}

/// PES timestamp of the first packet of a stream that opens with pictures it
/// cannot decode.
const FIRST_PACKET: u64 = 900_000;

/// Five pictures after the first packet, where the next intra picture is shown.
const LATE_INTRA: u64 = FIRST_PACKET + 5 * FRAME_TICKS as u64;

#[test]
fn the_zero_is_the_first_packet_even_when_its_pictures_cannot_be_decoded() {
    // A recording joined mid-GOP: the first packet holds the pictures that refer
    // to an intra picture the file does not have. The copy after it starts with
    // its own intra picture, shown five pictures later.
    let video = read_fixture("ibbp.m2v");
    let starts = picture_starts(&video);
    let mut orphans = video[..starts[0]].to_vec();
    orphans.extend_from_slice(&video[starts[1]..]);
    let streams = [(VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO)];
    let units = [
        PesUnit {
            pid: VIDEO_PID,
            stream_id: 0xe0,
            payload: &orphans,
            pts: Some(FIRST_PACKET),
        },
        PesUnit {
            pid: VIDEO_PID,
            stream_id: 0xe0,
            payload: &video,
            pts: Some(LATE_INTRA),
        },
    ];
    let stream = mux_transport_stream(&streams, &units, &mut HashMap::new());
    let fragments = run(&stream, TimeZero::FirstVideoPicture);

    let shown = absolute_presentations(&fragments);
    // The intra picture is shown at its own timestamp less the first packet's.
    // A one-tick clone opens the unit, so allow for that tick.
    let expected = (LATE_INTRA - FIRST_PACKET) as i64;
    assert!(
        (expected..=expected + 1).contains(&shown[0]),
        "the first shown picture is at {} ticks, expected {expected}",
        shown[0]
    );
}

#[test]
fn an_open_gop_that_opens_the_file_shows_nothing_before_zero() {
    // The file opens on an intra picture whose two leading B pictures display
    // before it. They refer to a GOP the file does not have, so they are
    // dropped, and their slots must not turn into time before zero.
    let video = read_fixture("open_gop_leading_bb.m2v");
    let packets = group_as_packets(&video, 1, FIRST_PACKET);
    let units: Vec<PesUnit> = packets
        .iter()
        .map(|(payload, pts)| PesUnit {
            pid: VIDEO_PID,
            stream_id: 0xe0,
            payload: payload.as_slice(),
            pts: Some(*pts),
        })
        .collect();
    let streams = [(VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO)];
    let stream = mux_transport_stream(&streams, &units, &mut HashMap::new());
    let fragments = run(&stream, TimeZero::FirstVideoPicture);

    let mut shown = absolute_presentations(&fragments);
    assert!(
        shown.iter().all(|&tick| (0..1 << 32).contains(&tick)),
        "a picture is shown before zero or past the wrap: {:?}",
        &shown[..shown.len().min(6)]
    );
    shown.sort_unstable();
    assert!(
        shown[0] <= 1,
        "the first shown picture is at {} ticks, expected zero",
        shown[0]
    );
    // The pictures that remain keep one frame between each and the next.
    for pair in shown.windows(2) {
        assert_eq!(
            pair[1] - pair[0],
            FRAME_TICKS,
            "the spacing changed at {pair:?}"
        );
    }
}

/// The sound's track in the first fragment, if it has one: its base decode
/// time in samples, and the size of its first access unit (see `adts_stream`).
fn first_sound(fragments: &[Fragment]) -> Option<(u64, u32)> {
    let audio = tracks(child_media(fragments))
        .into_iter()
        .find(|t| t.id == 2)?;
    Some((audio.base, audio.samples[0].size))
}

/// A seek reopens the file with the origin the first session fixed. When the
/// 33-bit clock wrapped between that origin and the seek target, the stream
/// there carries small timestamps that are still after the origin, and the
/// pictures and the sound have to land that far after it.
#[test]
fn a_session_anchored_before_the_wrap_places_what_comes_after_it() {
    // The origin is 10 s before the wrap, and the stream opens 10 s after it
    // (`VIDEO_START`) with the sound half a second ahead of the picture.
    let origin = PTS_CLOCK - 900_000;
    let stream = leading_sound_stream(3);
    let mut session = Session::for_service(TranscodeOptions::default(), Some(origin), None)
        .with_time_zero(TimeZero::FirstVideoPicture);
    let mut fragments = Vec::new();
    for chunk in stream.chunks(64 * 1024) {
        fragments.extend(session.push(chunk).expect("push succeeds"));
    }
    fragments.extend(session.finish().expect("finish succeeds"));

    assert_eq!(
        media_starts(&fragments)[0],
        20.0,
        "the first fragment starts 20 s after the origin"
    );
    let shown = video_presentations(&fragments);
    // A one-tick clone opens the unit, so the first picture is a tick late.
    assert!(
        (1_800_000..=1_800_001).contains(&shown[0]),
        "the first picture is shown at {} ticks, expected 1800000",
        shown[0]
    );
    // The sound begins 19.5 s after the origin, which is 936000 samples at
    // 48 kHz. It is placed there, not at zero, and none of it is dropped as if
    // it had begun before the origin: the first frame is kept, and its size
    // says which frame it is.
    assert_eq!(
        first_sound(&fragments),
        Some((936_000, 32)),
        "the first fragment's sound starts half a second before its picture"
    );
}

/// The first session of a recording fixes the origin on the first picture. When
/// the sound begins before the clock wraps and the picture after it, the sound
/// is the earlier of the two, so the frames up to the origin go and the first
/// one kept starts within a frame of it.
#[test]
fn sound_that_began_before_the_wrap_is_cut_at_an_origin_after_it() {
    // The picture is a quarter of a second after the wrap, and the sound half a
    // second before the picture, which is a quarter of a second before it.
    let stream = leading_sound_stream_from(SOUND_LEAD / 2, 3);
    let fragments = run(&stream, TimeZero::FirstVideoPicture);

    // The arithmetic of
    // `sound_that_began_before_the_origin_starts_at_the_first_frame_after_it`:
    // 500 ms of lead is 23.4 frames, so the first 24 go and the 25th starts
    // 1080 ticks after the origin, which is 576 samples.
    assert_eq!(
        first_sound(&fragments),
        Some((576, 32 + 24 % 17)),
        "the first kept frame is frame 24, starting within a frame of zero"
    );
}
