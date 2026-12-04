//! The default timeline, under which the origin comes from the first unit, must
//! stay what it was before the time-zero option existed. This file only uses
//! API that predates that option, so the same file runs on the base commit to
//! produce the value pinned below.

mod support;

use std::collections::HashMap;

use mpeg2toh264::{Fragment, Session, TranscodeOptions};
use support::{
    adts_stream, fnv1a, mux_transport_stream, read_fixture, PesUnit, AUDIO_PID,
    STREAM_TYPE_AAC_ADTS, STREAM_TYPE_MPEG2_VIDEO, VIDEO_PID,
};

fn picture_starts(es: &[u8]) -> Vec<usize> {
    es.windows(4)
        .enumerate()
        .filter(|(_, window)| *window == [0, 0, 1, 0])
        .map(|(at, _)| at)
        .collect()
}

#[test]
fn preroll_output_is_unchanged_when_the_stream_opens_on_a_predicted_picture() {
    // The first packet holds the pictures that refer to an intra picture the
    // stream does not have. The complete copy after it carries its own intra
    // picture, five pictures later, and sound that starts half a second ahead of
    // the picture.
    let video = read_fixture("ibbp.m2v");
    let starts = picture_starts(&video);
    let mut orphans = video[..starts[0]].to_vec();
    orphans.extend_from_slice(&video[starts[1]..]);
    let audio = adts_stream(28, 3, 2);
    let streams = [
        (VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO),
        (AUDIO_PID, STREAM_TYPE_AAC_ADTS),
    ];
    let picture: u64 = 900_000;
    let copy = picture + 5 * 3_600;
    let units = [
        PesUnit {
            pid: VIDEO_PID,
            stream_id: 0xe0,
            payload: &orphans,
            pts: Some(picture),
        },
        PesUnit {
            pid: AUDIO_PID,
            stream_id: 0xc0,
            payload: &audio,
            pts: Some(picture - 45_000),
        },
        PesUnit {
            pid: VIDEO_PID,
            stream_id: 0xe0,
            payload: &video,
            pts: Some(copy),
        },
        PesUnit {
            pid: AUDIO_PID,
            stream_id: 0xc0,
            payload: &audio,
            pts: Some(copy - 45_000),
        },
    ];
    let stream = mux_transport_stream(&streams, &units, &mut HashMap::new());

    let mut session = Session::for_service(TranscodeOptions::default(), None, None);
    let mut fragments = Vec::new();
    for chunk in stream.chunks(64 * 1024) {
        fragments.extend(session.push(chunk).expect("push succeeds"));
    }
    fragments.extend(session.finish().expect("finish succeeds"));

    let mut bytes = Vec::new();
    for fragment in &fragments {
        if let Fragment::Init { data, .. } | Fragment::Media { data, .. } = fragment {
            bytes.extend_from_slice(data);
        }
    }
    assert_eq!(
        (fragments.len(), fnv1a(&bytes)),
        // Measured at base commit 8f06b50, which predates the option.
        (3, 15_467_501_393_941_692_712),
        "fragment count and FNV-1a of every fragment byte"
    );
}
