//! Sound that goes on at another sample rate, whether another stream was chosen
//! or the one playing changed: everything has to stay where the source had it.

mod support;

use std::collections::HashMap;

use mpeg2toh264::mpeg2::headers::parse_elementary_stream;
use mpeg2toh264::{Fragment, Session, SoundSegment, TranscodeOptions};
use support::{
    adts_frame_with_payload, mux_transport_stream, read_fixture, PesUnit, AUDIO_PID,
    STREAM_TYPE_AAC_ADTS, STREAM_TYPE_MPEG2_VIDEO, VIDEO_PID,
};

const OTHER_AUDIO_PID: u16 = 0x103;
const START: u64 = 900_000;
const MAIN: u8 = 0xa7;
const OTHER: u8 = 0xb9;
/// What a timestamp may be off by: two roundings to a tick, and the millisecond
/// one stream may run into the next by.
const NEAR: f64 = 0.0017;
/// The picture opens with one shown a slot before the one its timestamp is for,
/// so that much of the presentation comes before everything the source times.
const LEAD: f64 = 1.0 / 25.0;

fn rate_index(rate: u32) -> u8 {
    match rate {
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        _ => unreachable!("not a rate these tests use"),
    }
}

fn seconds_of(units: usize, rate: u32) -> f64 {
    units as f64 * 1024.0 / rate as f64
}

/// One sound stream, given as the rates it goes through and when it takes each
/// of them up.
struct Sound {
    pid: u16,
    mark: u8,
    rates: Vec<(f64, u32)>,
    /// Access units to a packet, which is how far it can run past the others.
    packet: usize,
    /// Seconds of it that never arrived.
    lost: std::ops::Range<f64>,
    /// Seconds of it whose packets carry no timestamp.
    untimed: std::ops::Range<f64>,
}

impl Sound {
    fn at(pid: u16, mark: u8, rate: u32) -> Self {
        Self {
            pid,
            mark,
            rates: vec![(0.0, rate)],
            packet: 3,
            lost: 0.0..0.0,
            untimed: 0.0..0.0,
        }
    }

    fn rate_at(&self, time: f64) -> u32 {
        let reached = |&&(from, _): &&(f64, u32)| time >= from - 1e-9;
        let rate = self.rates.iter().rev().find(reached);
        rate.expect("a rate from the start").1
    }

    /// Every packet up to `end`: its timestamp and what is in it. An access
    /// unit says which it is by its time in milliseconds.
    fn packets(&self, end: f64) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let mut time = 0.0;
        while time < end {
            let begins = time;
            let mut data = Vec::new();
            for _ in 0..self.packet {
                let rate = self.rate_at(time);
                let ms = (time * 1000.0f64).round() as usize;
                let unit = [0x20, self.mark, (ms >> 8) as u8, ms as u8, 0x55, self.mark];
                data.extend(adts_frame_with_payload(rate_index(rate), 2, &unit));
                time += seconds_of(1, rate);
            }
            if !self.lost.contains(&begins) {
                out.push((START + (begins * 90_000.0).round() as u64, data));
            }
        }
        out
    }
}

fn mux(copies: usize, sounds: &[Sound]) -> Vec<u8> {
    let picture = read_fixture("ibbp.m2v");
    let pictures = parse_elementary_stream(&picture).expect("parses").len() as u64;
    let group = pictures * (90_000 / 25);
    let mut streams = vec![(VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO)];
    streams.extend(sounds.iter().map(|sound| (sound.pid, STREAM_TYPE_AAC_ADTS)));
    let end = copies as f64 * group as f64 / 90_000.0;
    let packets: Vec<_> = sounds
        .iter()
        .map(|sound| (sound, sound.packets(end)))
        .collect();
    let mut continuity = HashMap::new();
    let mut out = Vec::new();
    for copy in 0..copies as u64 {
        let span = START + copy * group..START + (copy + 1) * group;
        let mut units = vec![PesUnit {
            pid: VIDEO_PID,
            stream_id: 0xe0,
            payload: &picture,
            pts: Some(span.start),
        }];
        let mut due: Vec<_> = packets
            .iter()
            .flat_map(|(sound, packets)| packets.iter().map(move |packet| (*sound, packet)))
            .filter(|(_, (pts, _))| span.contains(pts))
            .collect();
        due.sort_by_key(|(_, (pts, _))| *pts);
        units.extend(due.into_iter().map(|(sound, (pts, data))| PesUnit {
            pid: sound.pid,
            stream_id: 0xc0,
            payload: data,
            pts: (!sound.untimed.contains(&((pts - START) as f64 / 90_000.0))).then_some(*pts),
        }));
        out.extend(mux_transport_stream(&streams, &units, &mut continuity));
    }
    out
}

fn boxes(data: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let size = long(data, at);
        out.push((&data[at + 4..at + 8], &data[at + 8..at + size]));
        at += size;
    }
    out
}

fn long(data: &[u8], at: usize) -> usize {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

fn child<'a>(data: &'a [u8], want: &[u8]) -> Option<&'a [u8]> {
    boxes(data)
        .into_iter()
        .find_map(|(kind, body)| (kind == want).then_some(body))
}

/// One access unit on the track: when it plays and for how long, whose it is,
/// and when the source had it.
#[derive(Clone, Copy, Debug)]
struct Unit {
    time: f64,
    length: f64,
    mark: u8,
    source: f64,
}

impl Unit {
    /// How late it is heard.
    fn off(&self) -> f64 {
        self.time - LEAD - self.source
    }
}

/// The sound of a run of fragments, played under what each was described by.
#[derive(Default)]
struct Track {
    rate: u32,
    units: Vec<Unit>,
}

impl Track {
    fn take(&mut self, fragment: &Fragment) {
        match fragment {
            Fragment::Init { data, sound, .. } => {
                let data = sound.as_ref().map_or(data, |sound| &sound.data);
                // The sound's is the last track described.
                let mdhd = data.windows(4).rposition(|window| window == b"mdhd");
                self.rate = long(data, mdhd.expect("a track") + 16) as u32;
            }
            Fragment::Media { data, sound, .. } => {
                let segment = sound.as_ref().unwrap_or(data);
                let moof = child(segment, b"moof").expect("a moof");
                for (_, traf) in boxes(moof).into_iter().filter(|(kind, _)| *kind == b"traf") {
                    if long(child(traf, b"tfhd").unwrap(), 4) == 2 {
                        self.append(segment, traf);
                    }
                }
            }
            Fragment::PrivateStream { .. } => {}
        }
    }

    fn append(&mut self, segment: &[u8], traf: &[u8]) {
        let tfdt = child(traf, b"tfdt").unwrap();
        let start = (long(tfdt, 4) << 32 | long(tfdt, 8)) as f64 / self.rate as f64;
        let trun = child(traf, b"trun").unwrap();
        let mut from = long(trun, 8);
        for sample in 0..long(trun, 4) {
            let size = long(trun, 12 + sample * 8 + 4);
            let unit = &segment[from..from + size];
            self.units.push(Unit {
                time: start + seconds_of(sample, self.rate),
                length: seconds_of(1, self.rate),
                mark: unit[1],
                source: ((unit[2] as usize) << 8 | unit[3] as usize) as f64 / 1000.0,
            });
            from += size;
        }
    }

    /// Put sound handed back over what is at the same times.
    fn lay_over(&mut self, segments: &[SoundSegment]) {
        for segment in segments {
            let mut laid = Track {
                rate: self.rate,
                units: Vec::new(),
            };
            let traf = child(child(&segment.data, b"moof").unwrap(), b"traf").unwrap();
            laid.append(&segment.data, traf);
            let span = segment.start - 0.001..laid.end() - 0.001;
            self.units.retain(|unit| !span.contains(&unit.time));
            self.units.extend(laid.units);
            self.units.sort_by(|a, b| a.time.total_cmp(&b.time));
        }
    }

    /// Every unit is where the source had it, and none runs into the next or
    /// leaves more than one of itself empty in front of it.
    fn assert_in_place(&self) {
        for (at, unit) in self.units.iter().enumerate() {
            // A few lost ones are covered by repeating the one after them.
            let repeated = self.units[at + 1..]
                .iter()
                .any(|later| (later.mark, later.source) == (unit.mark, unit.source));
            assert!(
                repeated || unit.off().abs() < NEAR,
                "out of place: {unit:?}"
            );
        }
        for pair in self.units.windows(2) {
            let gap = pair[1].time - (pair[0].time + pair[0].length);
            assert!(
                (-0.0001..pair[1].length).contains(&gap),
                "{gap} s between {:?} and {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    fn end(&self) -> f64 {
        self.units
            .last()
            .map_or(0.0, |unit| unit.time + unit.length)
    }
}

/// Feed `stream`, choosing each sound of `choices` once that much has gone in.
fn play(mut session: Session, stream: &[u8], choices: &[(f64, u16)]) -> Track {
    let mut track = Track::default();
    let chunks: Vec<&[u8]> = stream.chunks(4 * 1024).collect();
    let mut choices = choices.iter().peekable();
    for (index, chunk) in chunks.iter().enumerate() {
        while let Some((_, pid)) =
            choices.next_if(|(after, _)| index as f64 >= after * chunks.len() as f64)
        {
            let laid = session
                .replace_audio(Some(*pid), None, 0.0)
                .expect("it can be asked for");
            track.lay_over(&laid);
        }
        for fragment in session.push(chunk).expect("push succeeds") {
            track.take(&fragment);
        }
    }
    for fragment in session.finish().expect("finish succeeds") {
        track.take(&fragment);
    }
    track
}

fn apart() -> Session {
    Session::new(TranscodeOptions::default()).with_sound_apart()
}

const COPIES: usize = 20;

#[test]
fn a_sound_chosen_at_another_rate_is_heard_with_its_picture() {
    for (main, other) in [(48_000, 32_000), (32_000, 48_000), (48_000, 44_100)] {
        // Packets that end together, and ones that run far past the switch.
        for packet in [3, 17] {
            let mut second = Sound::at(OTHER_AUDIO_PID, OTHER, other);
            second.packet = packet;
            let mut first = Sound::at(AUDIO_PID, MAIN, main);
            first.packet = packet;
            let stream = mux(COPIES, &[first, second]);
            for session in [apart(), Session::new(TranscodeOptions::default())] {
                let track = play(session, &stream, &[(0.4, OTHER_AUDIO_PID)]);
                track.assert_in_place();
                let turned = track.units.iter().position(|unit| unit.mark == OTHER);
                let turned = turned.expect("the choice is heard");
                assert!(turned > 0, "the first sound was heard before it");
                assert!(track.units[turned..].iter().all(|unit| unit.mark == OTHER));
                assert!(track.end() > track.units[turned].time + 2.0);
            }
        }
    }
}

#[test]
fn going_back_and_forth_does_not_add_up() {
    let stream = mux(
        3 * COPIES,
        &[
            Sound::at(AUDIO_PID, MAIN, 48_000),
            Sound::at(OTHER_AUDIO_PID, OTHER, 44_100),
        ],
    );
    let choices: Vec<_> = (1..9)
        .map(|at| {
            (
                at as f64 / 10.0 + 0.05,
                [AUDIO_PID, OTHER_AUDIO_PID][at % 2],
            )
        })
        .collect();
    let track = play(apart(), &stream, &choices);
    track.assert_in_place();
    let turns = track
        .units
        .windows(2)
        .filter(|pair| pair[0].mark != pair[1].mark)
        .count();
    assert_eq!(turns, 8);
}

#[test]
fn a_stream_that_changes_its_own_rate_stays_in_place() {
    let mut sound = Sound::at(AUDIO_PID, MAIN, 48_000);
    // The change falls where the packets before it end.
    let changes = seconds_of(3 * 40, 48_000);
    sound.rates.push((changes, 32_000));
    let track = play(apart(), &mux(COPIES, &[sound]), &[]);
    track.assert_in_place();
    let first = track.units.iter().find(|unit| unit.length > 0.03);
    assert!((first.expect("the second rate").source - changes).abs() < 0.001);
    assert!(track.end() > changes + 2.0);
}

#[test]
fn a_rate_that_changes_within_a_packet_stays_in_place() {
    const PACKET: usize = 8;
    for (from, to) in [(48_000, 32_000), (32_000, 48_000), (48_000, 44_100)] {
        // How much of the packet is at the new rate decides how far off it is
        // to measure all of it in the old one.
        for left in [1, 4, 7] {
            let mut sound = Sound::at(AUDIO_PID, MAIN, from);
            sound.packet = PACKET;
            let packet = seconds_of(15 * PACKET, from);
            let changes = packet + seconds_of(left, from);
            sound.rates.push((changes, to));
            // With a timestamp on that packet, and without.
            for untimed in [0.0..0.0, packet - 0.001..packet + 0.001] {
                sound.untimed = untimed;
                let stream = mux(COPIES / 2, std::slice::from_ref(&sound));
                for session in [apart(), Session::new(TranscodeOptions::default())] {
                    let track = play(session, &stream, &[]);
                    track.assert_in_place();
                    let length = seconds_of(1, to);
                    let turned = |unit: &&Unit| (unit.length - length).abs() < 1e-9;
                    let first = track.units.iter().find(turned);
                    assert!((first.expect("the second rate").source - changes).abs() < 0.001);
                    assert!(track.end() > changes + 1.0);
                }
            }
        }
    }
}

#[test]
fn sound_lost_where_the_rate_changes_leaves_the_rest_in_place() {
    let mut sound = Sound::at(AUDIO_PID, MAIN, 48_000);
    let changes = seconds_of(3 * 40, 48_000);
    sound.rates.push((changes, 32_000));
    sound.lost = changes - 0.3..changes + 0.3;
    let track = play(apart(), &mux(COPIES, &[sound]), &[]);
    // What fills the hole says nothing of where it is from.
    let after = |unit: &&Unit| unit.mark == MAIN && unit.source > changes + 0.31;
    let rest: Vec<_> = track.units.iter().filter(after).collect();
    assert!(rest.len() > 50);
    for unit in rest {
        assert!(unit.off().abs() < NEAR, "{unit:?}");
    }
}

#[test]
fn sound_at_the_new_rate_can_still_be_replaced() {
    const THIRD_AUDIO_PID: u16 = 0x104;
    const THIRD: u8 = 0xc3;
    let stream = mux(
        COPIES,
        &[
            Sound::at(AUDIO_PID, MAIN, 48_000),
            Sound::at(OTHER_AUDIO_PID, OTHER, 32_000),
            Sound::at(THIRD_AUDIO_PID, THIRD, 32_000),
        ],
    );
    let mut session = apart();
    let mut track = Track::default();
    let chunks: Vec<&[u8]> = stream.chunks(4 * 1024).collect();
    let mut laid = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        if index == chunks.len() / 3 {
            session
                .replace_audio(Some(OTHER_AUDIO_PID), None, 0.0)
                .unwrap();
        }
        if index == chunks.len() * 2 / 3 {
            laid = session
                .replace_audio(Some(THIRD_AUDIO_PID), None, 0.0)
                .unwrap();
        }
        for fragment in session.push(chunk).unwrap() {
            track.take(&fragment);
        }
    }
    let turned = track
        .units
        .iter()
        .find(|unit| unit.mark == OTHER)
        .unwrap()
        .time;
    assert!((laid.first().expect("it goes back").start - turned).abs() < 0.033);
    let mut over = Track {
        rate: 32_000,
        units: Vec::new(),
    };
    over.lay_over(&laid);
    assert!(over.units.iter().all(|unit| unit.mark == THIRD));
    for unit in &over.units {
        assert!(unit.off().abs() < 0.017, "{unit:?}");
    }
}

#[test]
fn sound_after_a_change_within_a_packet_can_still_be_replaced() {
    let mut first = Sound::at(AUDIO_PID, MAIN, 48_000);
    first.packet = 8;
    let changes = seconds_of(8 * 15 + 1, 48_000);
    first.rates.push((changes, 32_000));
    let stream = mux(COPIES, &[first, Sound::at(OTHER_AUDIO_PID, OTHER, 32_000)]);
    let mut session = apart();
    let mut track = Track::default();
    for chunk in stream[..stream.len() / 2].chunks(4 * 1024) {
        for fragment in session.push(chunk).unwrap() {
            track.take(&fragment);
        }
    }
    let laid = session
        .replace_audio(Some(OTHER_AUDIO_PID), None, 0.0)
        .unwrap();
    let start = laid.first().expect("it goes back").start;
    assert!((start - LEAD - changes).abs() < 0.033);
    let mut over = Track {
        rate: 32_000,
        units: Vec::new(),
    };
    over.lay_over(&laid);
    assert!(over.units.iter().all(|unit| unit.mark == OTHER));
    for unit in &over.units {
        assert!(unit.off().abs() < 0.017, "{unit:?}");
    }
}
