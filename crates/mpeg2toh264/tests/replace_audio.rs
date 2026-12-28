//! Changing the sound of fragments already handed out: what `replace_audio`
//! gives back, laid over what came before it the way a `SourceBuffer` would.

mod support;

use std::collections::{BTreeMap, HashMap};

use mpeg2toh264::mpeg2::headers::parse_elementary_stream;
use mpeg2toh264::{DualMono, Fragment, Progress, Session, SoundSegment, TranscodeOptions};
use support::{
    adts_frame_with_payload, mux_transport_stream, read_fixture, PesUnit, AUDIO_PID,
    STREAM_TYPE_AAC_ADTS, STREAM_TYPE_MPEG2_VIDEO, VIDEO_PID,
};

const OTHER_AUDIO_PID: u16 = 0x103;
/// Ticks in one access unit at 48 kHz.
const UNIT: u64 = 1024 * 90_000 / 48_000;
const START: u64 = 900_000;
const MAIN: u8 = 0xa7;
const OTHER: u8 = 0xb9;

/// One access unit that says which stream it is from and where it was there. It
/// opens as a channel pair, which is what goes through to the fragment as it is.
fn marked(mark: u8, number: usize) -> Vec<u8> {
    vec![0x20, mark, (number >> 8) as u8, number as u8, 0x55, mark]
}

/// What two sounds and a picture are to be muxed from.
struct Bilingual {
    copies: usize,
    /// Where the second sound's access units begin against the first's.
    offset: u64,
    /// Access units of the second sound that never arrived.
    lost: std::ops::Range<usize>,
    /// Ticks both sounds and the picture jump by halfway through.
    jump: u64,
    /// Channel configuration of the second sound.
    channels: u8,
}

impl Default for Bilingual {
    fn default() -> Self {
        Self {
            copies: 8,
            offset: 0,
            lost: 0..0,
            jump: 0,
            channels: 2,
        }
    }
}

impl Bilingual {
    fn mux(&self) -> Vec<u8> {
        let picture = read_fixture("ibbp.m2v");
        let pictures = parse_elementary_stream(&picture).expect("parses").len() as u64;
        let group = pictures * (90_000 / 25);
        let streams = &[
            (VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO),
            (AUDIO_PID, STREAM_TYPE_AAC_ADTS),
            (OTHER_AUDIO_PID, STREAM_TYPE_AAC_ADTS),
        ];
        let mut out = Vec::new();
        let mut continuity = HashMap::new();
        let mut sent = 0usize;
        for copy in 0..self.copies as u64 {
            let jumped = if copy >= self.copies as u64 / 2 {
                self.jump
            } else {
                0
            };
            let mut payloads = Vec::new();
            // Three access units to a packet, as a broadcast sends several.
            while (sent as u64) * UNIT < (copy + 1) * group {
                let (mut main, mut other) = (Vec::new(), Vec::new());
                let first = sent;
                for number in first..first + 3 {
                    main.extend(adts_frame_with_payload(3, 2, &marked(MAIN, number)));
                    if !self.lost.contains(&number) {
                        other.extend(adts_frame_with_payload(3, self.channels, &{
                            if self.channels == 2 {
                                marked(OTHER, number)
                            } else {
                                five_point_one(number)
                            }
                        }));
                    }
                }
                sent += 3;
                payloads.push((START + jumped + first as u64 * UNIT, main, other));
            }
            let mut units = vec![PesUnit {
                pid: VIDEO_PID,
                stream_id: 0xe0,
                payload: &picture,
                pts: Some(START + jumped + copy * group),
            }];
            for (pts, main, other) in &payloads {
                units.push(PesUnit {
                    pid: AUDIO_PID,
                    stream_id: 0xc0,
                    payload: main,
                    pts: Some(*pts),
                });
                if !other.is_empty() {
                    units.push(PesUnit {
                        pid: OTHER_AUDIO_PID,
                        stream_id: 0xc1,
                        payload: other,
                        pts: Some(*pts + self.offset),
                    });
                }
            }
            out.extend(mux_transport_stream(streams, &units, &mut continuity));
        }
        out
    }
}

/// Bits written one after another, padded to a byte.
#[derive(Default)]
struct Bits(String);

impl Bits {
    fn put(&mut self, width: usize, value: usize) {
        self.0.push_str(&format!("{value:0width$b}"));
    }

    /// An `individual_channel_stream` with nothing coded in it.
    fn silent_channel(&mut self, gain: usize) {
        self.put(8, gain);
        self.put(14, 0);
    }

    fn bytes(mut self) -> Vec<u8> {
        self.put(3, 7);
        while self.0.len() % 8 != 0 {
            self.0.push('0');
        }
        self.0
            .as_bytes()
            .chunks(8)
            .map(|byte| byte.iter().fold(0, |value, bit| value << 1 | (bit - b'0')))
            .collect()
    }
}

/// An access unit a 5.1 configuration describes, saying which one it is in the
/// gains of its channels.
fn five_point_one(number: usize) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.put(7, 0); // the centre
    bits.silent_channel(number >> 8);
    for tag in 0..2 {
        bits.put(3, 1);
        bits.put(4, tag);
        bits.put(1, 0);
        bits.silent_channel(number & 0xff);
        bits.silent_channel(0);
    }
    bits.put(7, 3 << 4); // the low frequencies
    bits.silent_channel(0);
    bits.bytes()
}

/// Two services in one access unit, told apart by their gain.
fn dual_mono(number: usize) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.put(7, 0);
    bits.silent_channel(0x80 | (number & 0x3f));
    bits.put(7, 1);
    bits.silent_channel(0x40 | (number & 0x3f));
    bits.bytes()
}

fn boxes(data: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        out.push((&data[at + 4..at + 8], &data[at + 8..at + size]));
        at += size;
    }
    out
}

fn child<'a>(data: &'a [u8], want: &[u8]) -> Option<&'a [u8]> {
    boxes(data)
        .into_iter()
        .find(|(kind, _)| *kind == want)
        .map(|(_, body)| body)
}

fn long(data: &[u8], at: usize) -> usize {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

/// The track a `SourceBuffer` would be holding: what is at each time, and what
/// was said of the sound when it was put there.
#[derive(Default)]
struct Heard {
    units: BTreeMap<u64, (Vec<u8>, u8)>,
    channels: u8,
}

impl Heard {
    fn describe(&mut self, init: &[u8]) {
        let at = init
            .windows(4)
            .position(|window| window == b"mp4a")
            .expect("the init segment describes the sound");
        self.channels = init[at + 21];
    }

    fn append(&mut self, segment: &[u8]) {
        let moof = child(segment, b"moof").expect("a moof");
        assert_eq!(boxes(moof).len(), 2, "a segment of sound and nothing else");
        let traf = child(moof, b"traf").expect("a traf");
        assert_eq!(long(child(traf, b"tfhd").unwrap(), 4), 2, "the sound");
        let tfdt = child(traf, b"tfdt").unwrap();
        let start = (long(tfdt, 4) as u64) << 32 | long(tfdt, 8) as u64;
        let trun = child(traf, b"trun").unwrap();
        let mut from = long(trun, 8);
        for sample in 0..long(trun, 4) {
            let size = long(trun, 12 + sample * 8 + 4);
            self.units.insert(
                start + sample as u64 * 1024,
                (segment[from..from + size].to_vec(), self.channels),
            );
            from += size;
        }
    }

    fn take(&mut self, given: &Given) {
        match given {
            Given::Fragment(Fragment::Init { sound, .. }) => {
                self.describe(&sound.as_ref().expect("there is sound").data);
            }
            Given::Fragment(Fragment::Media { sound, .. }) => {
                if let Some(sound) = sound {
                    self.append(sound);
                }
            }
            Given::Fragment(Fragment::PrivateStream { .. }) => {}
            Given::Sound(segment) => {
                if let Some(init) = &segment.init {
                    self.describe(&init.data);
                }
                self.append(&segment.data);
            }
        }
    }

    fn all(given: &[Given]) -> Self {
        let mut heard = Self::default();
        for given in given {
            heard.take(given);
        }
        heard
    }

    /// Which access unit is at each step of the track, and from which sound.
    fn numbers(&self) -> Vec<(u8, usize)> {
        self.units
            .values()
            .map(|(data, _)| (data[1], (data[2] as usize) << 8 | data[3] as usize))
            .collect()
    }

    fn has_no_hole(&self) -> bool {
        let times: Vec<u64> = self.units.keys().copied().collect();
        times.windows(2).all(|pair| pair[1] - pair[0] == 1024)
    }
}

/// One thing a session gave back, in the order it did.
#[derive(Clone)]
enum Given {
    Fragment(Fragment),
    Sound(SoundSegment),
}

fn session() -> Session {
    Session::new(TranscodeOptions::default()).with_sound_apart()
}

fn kept(fragments: Vec<Fragment>) -> impl Iterator<Item = Given> {
    fragments.into_iter().map(Given::Fragment)
}

/// Feed `stream`, asking for something once `after` of it has gone in. Says
/// everything that came out, how much of it before that, and what was given for
/// the asking.
fn run(
    stream: &[u8],
    after: f64,
    ask: impl FnOnce(&mut Session) -> Vec<SoundSegment>,
) -> (Vec<Given>, usize, Vec<SoundSegment>) {
    let mut session = session();
    let chunks: Vec<&[u8]> = stream.chunks(16 * 1024).collect();
    let at = (chunks.len() as f64 * after) as usize;
    let mut ask = Some(ask);
    let mut out = Vec::new();
    let mut before = 0;
    let mut laid = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        if index == at {
            before = out.len();
            laid = ask.take().expect("asked once")(&mut session);
            out.extend(laid.iter().cloned().map(Given::Sound));
        }
        out.extend(kept(session.push(chunk).expect("push succeeds")));
    }
    out.extend(kept(session.finish().expect("finish succeeds")));
    (out, before, laid)
}

fn to_other(session: &mut Session) -> Vec<SoundSegment> {
    session
        .replace_audio(Some(OTHER_AUDIO_PID), None, 0.0)
        .expect("the other sound is laid down")
}

#[test]
fn the_other_sound_takes_the_place_of_all_that_went_out() {
    let stream = Bilingual::default().mux();
    let straight = Heard::all(&run(&stream, 0.5, |_| Vec::new()).0);
    let (fragments, before, given) = run(&stream, 0.5, to_other);

    assert!(before > 2, "some of the first sound had gone out");
    let old = Heard::all(&fragments[..before]);
    assert!(old.numbers().iter().all(|&(mark, _)| mark == MAIN));

    let heard = Heard::all(&fragments);
    let expected: Vec<(u8, usize)> = straight
        .numbers()
        .into_iter()
        .map(|(_, number)| (OTHER, number))
        .collect();
    assert_eq!(
        heard.numbers(),
        expected,
        "every access unit is the other sound's, at the place the first had it"
    );
    assert_eq!(
        heard.units.keys().collect::<Vec<_>>(),
        straight.units.keys().collect::<Vec<_>>()
    );

    // Nothing that needs describing again, and from as far back as it was read.
    assert_eq!(given.len(), 1);
    assert_eq!(given[0].init, None);
    assert!(given[0].start < 0.2, "from {}", given[0].start);
    // The picture is not asked for anything on account of it.
    let pictures = |given: &[Given]| -> Vec<Vec<u8>> {
        given
            .iter()
            .filter_map(|given| match given {
                Given::Fragment(Fragment::Media { data, .. }) => {
                    let moof = child(data, b"moof").expect("a moof");
                    Some([child(moof, b"traf")?, child(data, b"mdat")?].concat())
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        pictures(&fragments),
        pictures(&run(&stream, 0.5, |_| Vec::new()).0)
    );
}

#[test]
fn sound_handed_out_with_the_picture_is_changed_from_here_on() {
    let stream = Bilingual::default().mux();
    let half = stream.len() / 2 / 188 * 188;
    let mut session = Session::new(TranscodeOptions::default());
    let mut fragments = session.push(&stream[..half]).unwrap();
    assert!(to_other(&mut session).is_empty());
    let before = fragments.len();
    fragments.extend(session.push(&stream[half..]).unwrap());
    fragments.extend(session.finish().unwrap());
    let other = |fragment: &Fragment| match fragment {
        Fragment::Media { data, sound, .. } => {
            assert!(sound.is_none());
            data.windows(6)
                .any(|run| run[..2] == [0x20, OTHER] && run[4..] == [0x55, OTHER])
        }
        _ => false,
    };
    assert!(!fragments[..before].iter().any(other));
    assert!(other(fragments.last().unwrap()));
}

#[test]
fn only_what_is_still_held_is_laid_down_again() {
    let stream = Bilingual::default().mux();
    let straight = Heard::all(&run(&stream, 0.5, |_| Vec::new()).0);
    let (fragments, _, given) = run(&stream, 0.5, |session| {
        session
            .replace_audio(Some(OTHER_AUDIO_PID), None, 1.0)
            .unwrap()
    });
    assert!((given[0].start - 1.0).abs() < 1024.0 / 48_000.0);
    let heard = Heard::all(&fragments);
    assert_eq!(heard.units.len(), straight.units.len());
    for (&time, (data, _)) in &heard.units {
        let over = (time + 1024) as f64 / 48_000.0 <= 1.0;
        assert_eq!(data[1], if over { MAIN } else { OTHER }, "at {time}");
    }
}

#[test]
fn going_back_to_the_first_sound_leaves_no_trace() {
    let stream = Bilingual::default().mux();
    let straight = Heard::all(&run(&stream, 0.5, |_| Vec::new()).0);
    let (fragments, _, _) = run(&stream, 0.5, |session| {
        let mut given = to_other(session);
        given.extend(session.replace_audio(Some(AUDIO_PID), None, 0.0).unwrap());
        given.extend(to_other(session));
        given.extend(session.replace_audio(Some(AUDIO_PID), None, 0.0).unwrap());
        given
    });
    assert_eq!(Heard::all(&fragments).units, straight.units);
}

#[test]
fn asking_for_what_is_playing_gives_nothing_back() {
    let stream = Bilingual::default().mux();
    let (_, _, given) = run(&stream, 0.5, |session| {
        session
            .replace_audio(Some(AUDIO_PID), Some(DualMono::Main), 0.0)
            .unwrap()
    });
    assert!(given.is_empty());

    // A choice between services says nothing of a stream with one in it, though
    // it is remembered for one that has two.
    let (_, _, given) = run(&stream, 0.5, |session| {
        session
            .replace_audio(None, Some(DualMono::Sub), 0.0)
            .unwrap()
    });
    assert!(given.is_empty());
}

#[test]
fn before_anything_has_gone_out_it_is_only_a_choice() {
    let stream = Bilingual::default().mux();
    let (fragments, before, given) = run(&stream, 0.0, to_other);
    assert_eq!((before, given.len()), (0, 0));
    assert!(Heard::all(&fragments)
        .numbers()
        .iter()
        .all(|&(mark, _)| mark == OTHER));
}

#[test]
fn a_choice_taken_back_before_it_takes_effect_leaves_none_behind() {
    let stream = Bilingual::default().mux();
    let mut session = session();
    let mut given: Vec<Given> = kept(session.push(&stream[..8 * 1024]).unwrap()).collect();
    assert!(given.is_empty() && session.audio_pid() == Some(AUDIO_PID));
    assert!(to_other(&mut session).is_empty());
    assert!(session
        .replace_audio(Some(AUDIO_PID), None, 0.0)
        .unwrap()
        .is_empty());
    given.extend(kept(session.push(&stream[8 * 1024..]).unwrap()));
    assert!(Heard::all(&given)
        .numbers()
        .iter()
        .all(|&(mark, _)| mark == MAIN));
}

#[test]
fn after_the_end_everything_can_still_be_replaced() {
    let stream = Bilingual::default().mux();
    let mut session = session();
    let mut fragments: Vec<Given> = kept(session.push(&stream).unwrap()).collect();
    fragments.extend(kept(session.finish().unwrap()));
    let length = Heard::all(&fragments).units.len();
    fragments.extend(to_other(&mut session).into_iter().map(Given::Sound));
    let heard = Heard::all(&fragments);
    assert_eq!(heard.units.len(), length);
    assert!(heard.numbers().iter().all(|&(mark, _)| mark == OTHER));
}

#[test]
fn sounds_whose_access_units_do_not_line_up_stay_whole() {
    // Half an access unit apart is where rounding could go either way from one
    // packet to the next, and drop or repeat one each time it changed its mind.
    for offset in [UNIT / 2 - 1, UNIT / 2, UNIT / 2 + 1, UNIT - 1] {
        let stream = Bilingual {
            offset,
            ..Bilingual::default()
        }
        .mux();
        let (fragments, _, _) = run(&stream, 0.5, to_other);
        let heard = Heard::all(&fragments);
        assert!(heard.has_no_hole(), "offset {offset}");
        // The very first may be what is left of the old sound, before the new
        // one begins.
        let numbers = &heard.numbers()[1..];
        assert!(
            numbers
                .windows(2)
                .all(|pair| pair[0].0 == OTHER && pair[1].1 == pair[0].1 + 1),
            "offset {offset}: {numbers:?}"
        );
    }
}

#[test]
fn a_hole_in_the_other_sound_does_not_move_what_follows_it() {
    let stream = Bilingual {
        lost: 30..33,
        ..Bilingual::default()
    }
    .mux();
    let straight = Heard::all(&run(&stream, 0.5, |_| Vec::new()).0).numbers();
    let (fragments, _, _) = run(&stream, 0.9, to_other);
    let heard = Heard::all(&fragments);
    assert!(heard.has_no_hole());
    for (at, (&(mark, number), &(_, expected))) in heard.numbers().iter().zip(&straight).enumerate()
    {
        assert_eq!(mark, OTHER);
        if !(30..33).contains(&expected) {
            assert_eq!(number, expected, "at {at}");
        }
    }
}

#[test]
fn a_jump_in_the_timestamps_moves_both_sounds_alike() {
    for jump in [60 * 90_000, 10 * 90_000] {
        let stream = Bilingual {
            jump,
            ..Bilingual::default()
        }
        .mux();
        let straight = Heard::all(&run(&stream, 0.9, |_| Vec::new()).0);
        let (fragments, _, _) = run(&stream, 0.9, to_other);
        let heard = Heard::all(&fragments);
        let place = |heard: &Heard| -> BTreeMap<usize, u64> {
            heard
                .units
                .iter()
                .filter(|(_, (data, _))| data.len() == 6)
                .map(|(&time, (data, _))| ((data[2] as usize) << 8 | data[3] as usize, time))
                .collect()
        };
        let (expected, places) = (place(&straight), place(&heard));
        assert!(places.len() + 1 >= expected.len());
        for (number, time) in places {
            let off = time.abs_diff(expected[&number]);
            assert!(off <= 1024, "jump {jump}: {number} is {off} samples away");
        }
    }
}

#[test]
fn a_sound_described_otherwise_brings_its_description() {
    let stream = Bilingual {
        channels: 6,
        ..Bilingual::default()
    }
    .mux();
    let (fragments, before, given) = run(&stream, 0.5, to_other);
    assert_eq!(given.len(), 1);
    assert!(given[0].init.is_some());
    let heard = Heard::all(&fragments);
    assert!(
        heard.units.values().all(|(_, channels)| *channels == 6),
        "each access unit is read under its own description"
    );
    let after = &fragments[before + given.len()..];
    assert!(
        !after
            .iter()
            .any(|fragment| matches!(fragment, Given::Fragment(Fragment::Init { .. }))),
        "and what follows goes on under it"
    );
}

#[test]
fn the_other_service_of_a_dual_mono_stream_is_laid_down_too() {
    let picture = read_fixture("ibbp.m2v");
    let group = parse_elementary_stream(&picture).unwrap().len() as u64 * (90_000 / 25);
    let mut continuity = HashMap::new();
    let mut stream = Vec::new();
    let mut sent = 0;
    for copy in 0..8u64 {
        let first = sent;
        let mut sound = Vec::new();
        while sent as u64 * UNIT < (copy + 1) * group {
            sound.extend(adts_frame_with_payload(3, 0, &dual_mono(sent)));
            sent += 1;
        }
        stream.extend(mux_transport_stream(
            &[
                (VIDEO_PID, STREAM_TYPE_MPEG2_VIDEO),
                (AUDIO_PID, STREAM_TYPE_AAC_ADTS),
            ],
            &[
                PesUnit {
                    pid: VIDEO_PID,
                    stream_id: 0xe0,
                    payload: &picture,
                    pts: Some(START + copy * group),
                },
                PesUnit {
                    pid: AUDIO_PID,
                    stream_id: 0xc0,
                    payload: &sound,
                    pts: Some(START + first as u64 * UNIT),
                },
            ],
            &mut continuity,
        ));
    }
    // The rebuilt pair opens with the element, its tag and one bit, and then
    // the gain that says which service this is and which access unit.
    let gains = |heard: &Heard| -> Vec<u8> {
        heard
            .units
            .values()
            .map(|(data, _)| data[1])
            .collect::<Vec<u8>>()
    };
    let straight = gains(&Heard::all(&run(&stream, 0.5, |_| Vec::new()).0));
    let (fragments, before, given) = run(&stream, 0.5, |session| {
        session
            .replace_audio(None, Some(DualMono::Sub), 0.0)
            .unwrap()
    });
    assert_eq!((before > 1, given.len()), (true, 1));
    assert!(straight.iter().all(|gain| gain & 0xc0 == 0x80));
    let expected: Vec<u8> = straight.iter().map(|gain| gain ^ 0xc0).collect();
    assert_eq!(gains(&Heard::all(&fragments)), expected);
}

#[test]
fn it_waits_for_pictures_being_converted_elsewhere() {
    let stream = Bilingual::default().mux();
    let mut session = session();
    let progress = session.push_deferred(&stream).unwrap();
    assert!(matches!(progress, Progress::Pending { .. }));
    assert!(session
        .replace_audio(Some(OTHER_AUDIO_PID), None, 0.0)
        .is_err());
}
