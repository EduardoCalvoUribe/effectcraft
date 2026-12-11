//! Animation ▸ Keyframe Assistant ▸ Import MIDI: a Standard MIDI File used as a score for visuals.
//!
//! The file is never played. Its notes become animatable data on a "MIDI" null layer, so any
//! property can follow them through the pick whip or an expression such as
//! `effect("Drums Hit")("Slider")`:
//!
//! * per track: **Gate** (100 while any note sounds), **Velocity** (of the newest sounding note),
//!   **Pitch** (its note number, kept after release) and **Hit** (a pulse at each note start that
//!   falls back to 0);
//! * per distinct pitch of a track (drum lanes, say): one slider holding that note's velocity
//!   while it sounds;
//! * a layer marker at every note start, to snap edits to.
//!
//! Format: the Standard MIDI Files 1.0 specification (tracks, delta times, tempo meta events).

use effectcraft_keyframe::{Keyframe, Value as KV};
use effectcraft_project::build::Ids;
use effectcraft_project::{LayerId, Marker};
use effectcraft_time::Tick;
use midly::{MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};
use serde_json::{Value, json};

use super::app_more::grouped;
use super::{CommandSpec, bad, comp_id, has_comp, layer_mut, str_p};
use crate::{EngineError, Result, Session};

const CMD: &str = "keys.midiImport";
/// Largest file read: a Standard MIDI File of a whole song is a few hundred KiB.
const MAX_BYTES: usize = 16 << 20;
/// More notes than this is refused whole, so a result is never silently partial.
const MAX_NOTES: usize = 200_000;
/// Per-pitch sliders of one track beyond this are not made (reported in the result).
const MAX_PITCH_SLIDERS: usize = 48;
/// A note shorter than this lasts this long, so every note has a gate.
const MIN_NOTE: f64 = 0.001;
const DEFAULT_DECAY: f64 = 0.25;

/// One note, in seconds from the start of the file.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub start: f64,
    pub end: f64,
    /// MIDI note number, 0–127.
    pub key: u8,
    /// Note-on velocity, 1–127.
    pub velocity: u8,
}

/// A track that has notes.
#[derive(Clone, Debug, PartialEq)]
pub struct MidiTrack {
    pub name: String,
    /// Sorted by start time.
    pub notes: Vec<Note>,
}

/// Ticks → seconds through the file's tempo changes.
struct Clock {
    /// (tick, seconds at that tick, seconds per tick from there on), by tick.
    segs: Vec<(u64, f64, f64)>,
}

impl Clock {
    fn metrical(ticks_per_beat: f64, mut tempos: Vec<(u64, u32)>) -> Clock {
        tempos.sort_by_key(|t| t.0);
        let spt = |us_per_beat: u32| us_per_beat.max(1) as f64 / 1e6 / ticks_per_beat;
        // The segment being built; it is kept once a later tempo change ends it.
        let mut seg = (0u64, 0.0f64, spt(500_000));
        let mut segs = vec![];
        for (tick, us) in tempos {
            let (t0, s0, r0) = seg;
            if tick > t0 {
                segs.push(seg);
                seg = (tick, s0 + (tick - t0) as f64 * r0, spt(us));
            } else {
                seg.2 = spt(us);
            }
        }
        segs.push(seg);
        Clock { segs }
    }

    fn fixed(ticks_per_second: f64) -> Clock {
        Clock { segs: vec![(0, 0.0, 1.0 / ticks_per_second)] }
    }

    fn seconds(&self, tick: u64) -> f64 {
        let i = self.segs.partition_point(|s| s.0 <= tick).saturating_sub(1);
        let (t0, s0, r) = self.segs[i];
        s0 + (tick - t0) as f64 * r
    }
}

/// The absolute tick of each event of a track.
fn ticks(track: &[TrackEvent]) -> Vec<u64> {
    let mut t = 0u64;
    track
        .iter()
        .map(|e| {
            t += e.delta.as_int() as u64;
            t
        })
        .collect()
}

/// The tracks of a Standard MIDI File that have notes, with note times in seconds.
pub fn parse_midi(bytes: &[u8]) -> std::result::Result<Vec<MidiTrack>, String> {
    if bytes.len() > MAX_BYTES {
        return Err(format!("the MIDI file is {} MiB; the limit is {} MiB", bytes.len() >> 20, MAX_BYTES >> 20));
    }
    let smf = Smf::parse(bytes).map_err(|e| format!("not a Standard MIDI File: {e}"))?;
    let clock = match smf.header.timing {
        Timing::Metrical(tpb) => {
            let mut tempos = vec![];
            for track in &smf.tracks {
                for (tick, e) in ticks(track).into_iter().zip(track) {
                    if let TrackEventKind::Meta(MetaMessage::Tempo(us)) = e.kind {
                        tempos.push((tick, us.as_int()));
                    }
                }
            }
            Clock::metrical(tpb.as_int().max(1) as f64, tempos)
        }
        Timing::Timecode(fps, sub) => Clock::fixed((fps.as_f32() as f64 * sub as f64).max(1.0)),
    };
    let mut out = vec![];
    let mut total = 0usize;
    for (n, track) in smf.tracks.iter().enumerate() {
        let (mut name, mut instrument) = (None, None);
        // Open notes by (channel, key), oldest first, so overlapping equal pitches pair up in order.
        let mut open: std::collections::HashMap<(u8, u8), std::collections::VecDeque<(u64, u8)>> = Default::default();
        let mut notes = vec![];
        let mut last = 0u64;
        let close = |notes: &mut Vec<Note>, key: u8, (from, vel): (u64, u8), to: u64| {
            notes.push(Note { start: clock.seconds(from), end: clock.seconds(to).max(clock.seconds(from) + MIN_NOTE), key, velocity: vel });
        };
        for (tick, e) in ticks(track).into_iter().zip(track) {
            last = tick;
            match e.kind {
                TrackEventKind::Meta(MetaMessage::TrackName(b)) if name.is_none() => name = Some(text(b)),
                TrackEventKind::Meta(MetaMessage::InstrumentName(b)) if instrument.is_none() => instrument = Some(text(b)),
                TrackEventKind::Midi { channel, message: MidiMessage::NoteOn { key, vel } } if vel.as_int() > 0 => {
                    open.entry((channel.as_int(), key.as_int())).or_default().push_back((tick, vel.as_int()));
                }
                TrackEventKind::Midi { channel, message: MidiMessage::NoteOn { key, .. } | MidiMessage::NoteOff { key, .. } } => {
                    if let Some(on) = open.get_mut(&(channel.as_int(), key.as_int())).and_then(|q| q.pop_front()) {
                        close(&mut notes, key.as_int(), on, tick);
                    }
                }
                _ => {}
            }
            if notes.len() + total > MAX_NOTES {
                return Err(format!("more than {MAX_NOTES} notes"));
            }
        }
        // A note still sounding at the end of its track ends there.
        for ((_, key), q) in open {
            for on in q {
                close(&mut notes, key, on, last);
            }
        }
        if notes.is_empty() {
            continue;
        }
        total += notes.len();
        notes.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.key.cmp(&b.key)));
        let name = name.or(instrument).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("Track {}", n + 1));
        out.push(MidiTrack { name, notes });
    }
    // Equal names would make the sliders indistinguishable.
    for i in 1..out.len() {
        let dups = out[..i].iter().filter(|t| t.name == out[i].name || t.name.starts_with(&format!("{} (", out[i].name))).count();
        if dups > 0 {
            out[i].name = format!("{} ({})", out[i].name, dups + 1);
        }
    }
    Ok(out)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

/// "C#4"; `shift` moves the octave numbering (1: note 60 is C5, 0: C4, the General MIDI usage).
pub fn note_name(key: u8, shift: i32) -> String {
    const N: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    format!("{}{}", N[(key % 12) as usize], key as i32 / 12 - 1 + shift)
}

/// A value over time as (seconds, value) steps: the value at each time it changes.
type Steps = Vec<(f64, f64)>;

/// What `pick` says of the newest-started sounding note, as steps from 0 s. While nothing sounds the
/// value is `idle`, or, with `None`, stays what it was (starting as that of the first note).
fn sweep(notes: &[&Note], idle: Option<f64>, pick: impl Fn(&Note) -> f64) -> Steps {
    let mut times: Vec<f64> = std::iter::once(0.0).chain(notes.iter().flat_map(|n| [n.start, n.end])).collect();
    times.sort_by(f64::total_cmp);
    times.dedup();
    let mut kept = notes.first().map_or(0.0, |n| pick(n));
    let mut steps: Steps = vec![];
    for t in times {
        // `notes` is sorted by start, so the last sounding one is the newest.
        let v = match notes.iter().rev().find(|n| n.start <= t && t < n.end) {
            Some(n) => {
                kept = pick(n);
                kept
            }
            None => idle.unwrap_or(kept),
        };
        if steps.last().is_none_or(|s| s.1 != v) {
            steps.push((t, v));
        }
    }
    steps
}

/// A pulse at each distinct note start: the loudest velocity there (0–100), falling linearly to 0
/// over `decay` seconds or, if sooner, before the next start. Steps are `(time, value, hold)`.
fn hits(notes: &[&Note], decay: f64) -> Vec<(f64, f64, bool)> {
    let mut starts: Vec<(f64, f64)> = vec![];
    for n in notes {
        let v = n.velocity as f64 / 127.0 * 100.0;
        match starts.last_mut() {
            Some(l) if l.0 == n.start => l.1 = l.1.max(v),
            _ => starts.push((n.start, v)),
        }
    }
    let mut keys: Vec<(f64, f64, bool)> = vec![(0.0, 0.0, true)];
    for (i, &(t, v)) in starts.iter().enumerate() {
        let gap = starts.get(i + 1).map_or(f64::INFINITY, |n| n.0 - t);
        let d = if gap > 0.002 { decay.min(gap - 0.001) } else { gap / 2.0 };
        if keys.last().is_some_and(|k| k.0 == t) {
            keys.pop();
        }
        keys.push((t, v, false));
        keys.push((t + d, 0.0, true));
    }
    keys
}

/// The sliders of a track: name suffix and keys as `(time, value, hold)`.
fn track_sliders(t: &MidiTrack, per_pitch: bool, decay: f64, shift: i32) -> (Vec<(String, Vec<(f64, f64, bool)>)>, Option<String>) {
    let all: Vec<&Note> = t.notes.iter().collect();
    let held = |s: Steps| s.into_iter().map(|(t, v)| (t, v, true)).collect::<Vec<_>>();
    let mut v = vec![
        ("Gate".to_string(), held(sweep(&all, Some(0.0), |_| 100.0))),
        ("Velocity".to_string(), held(sweep(&all, Some(0.0), |n| n.velocity as f64 / 127.0 * 100.0))),
        ("Pitch".to_string(), held(sweep(&all, None, |n| n.key as f64))),
        ("Hit".to_string(), hits(&all, decay)),
    ];
    let mut skipped = None;
    if per_pitch {
        let mut keys: Vec<u8> = t.notes.iter().map(|n| n.key).collect();
        keys.sort_unstable();
        keys.dedup();
        if keys.len() > MAX_PITCH_SLIDERS {
            skipped = Some(format!("{}: {} different pitches, per-pitch sliders are made for at most {MAX_PITCH_SLIDERS}", t.name, keys.len()));
        } else {
            for k in keys {
                let of: Vec<&Note> = t.notes.iter().filter(|n| n.key == k).collect();
                v.push((format!("{} ({k})", note_name(k, shift)), held(sweep(&of, Some(0.0), |n| n.velocity as f64 / 127.0 * 100.0))));
            }
        }
    }
    (v, skipped)
}

fn two_places(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Animation ▸ Keyframe Assistant ▸ Import MIDI: a "MIDI" null layer carrying the file's notes as
/// sliders and markers. One undo step. `{path, comp?, perPitch? = true, markers? = true,
/// decay? = 0.25 s, octaveShift? = 1}`.
fn midi_import(s: &mut Session, p: &Value) -> Result<Value> {
    let path = str_p(p, "path").ok_or_else(|| bad(CMD, "missing `path` (a .mid file)"))?;
    let cid = comp_id(s, p)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();
    let per_pitch = p.get("perPitch").and_then(Value::as_bool).unwrap_or(true);
    let with_markers = p.get("markers").and_then(Value::as_bool).unwrap_or(true);
    let decay = p.get("decay").and_then(Value::as_f64).filter(|d| d.is_finite() && *d > 0.0).unwrap_or(DEFAULT_DECAY);
    let shift = p.get("octaveShift").and_then(Value::as_i64).unwrap_or(1).clamp(-4, 4) as i32;
    let bytes = s.services.read_file(path).map_err(|e| EngineError::Other(format!("cannot read {path}: {e}")))?;
    let tracks = parse_midi(&bytes).map_err(|e| bad(CMD, e))?;
    if tracks.is_empty() {
        return Err(bad(CMD, "the MIDI file has no notes"));
    }
    let spec = effectcraft_effects::lookup("ec.control.slider").ok_or_else(|| EngineError::Other("Slider Control is missing".into()))?;
    let (mut sliders, mut skipped) = (vec![], vec![]);
    let mut summary = vec![];
    for t in &tracks {
        let (made, skip) = track_sliders(t, per_pitch, decay, shift);
        skipped.extend(skip);
        summary.push(json!({"track": t.name, "notes": t.notes.len(), "sliders": made.iter().map(|m| format!("{} {}", t.name, m.0)).collect::<Vec<_>>()}));
        sliders.extend(made.into_iter().map(|(n, k)| (format!("{} {}", t.name, n), k)));
    }
    let mut marks: Vec<(f64, String)> = vec![];
    if with_markers {
        for t in &tracks {
            marks.extend(t.notes.iter().map(|n| (n.start, format!("{} {} v{}", t.name, note_name(n.key, shift), n.velocity))));
        }
        marks.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    let name = format!("MIDI {}", std::path::Path::new(path).file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).trim().to_string();
    let notes: usize = tracks.iter().map(|t| t.notes.len()).sum();
    let length = tracks.iter().flat_map(|t| t.notes.iter()).fold(0.0f64, |m, n| m.max(n.end));
    let r = grouped(s, "Import MIDI", |s| {
        let nl = s.execute("layer.newNull", json!({"comp": cid.0, "name": name}))?["layer"].as_u64().unwrap_or(0);
        let lid = LayerId(nl);
        s.edit("Import MIDI", None, |proj, st| {
            let mut next = proj.next_id;
            let l = layer_mut(proj, cid, lid)?;
            let start = l.start_time;
            let fx = l.props.sub_mut("effects").ok_or_else(|| bad(CMD, "the null has no effects group"))?;
            for (sname, keys) in &sliders {
                let mut g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), sname, [comp.width as f64, comp.height as f64]);
                if let Some(pr) = g.get_mut("slider") {
                    pr.keys = keys
                        .iter()
                        .map(|&(t, v, hold)| {
                            let k = Keyframe::new(Tick::from_seconds_f64(t) - start, KV::Scalar(two_places(v)));
                            if hold { k.hold() } else { k }
                        })
                        .collect();
                }
                fx.children.push(g.into());
            }
            l.markers = marks.iter().map(|(t, c)| Marker { time: Tick::from_seconds_f64(*t) - start, comment: c.clone(), ..Default::default() }).collect();
            proj.next_id = next;
            st.selected_layers = vec![lid];
            Ok(())
        })?;
        Ok(json!({
            "layer": nl,
            "notes": notes,
            "seconds": two_places(length),
            "tracks": summary,
            "sliders": sliders.len(),
            "markers": marks.len(),
            "skipped": skipped,
        }))
    })?;
    Ok(r)
}

pub fn specs() -> Vec<CommandSpec> {
    vec![crate::cmd!(
        "keys.midiImport",
        "Import MIDI...",
        ["Animation", "Keyframe Assistant"],
        None,
        "{path: .mid file, comp?, perPitch? = true, markers? = true, decay? seconds = 0.25, octaveShift? = 1}",
        has_comp,
        midi_import
    )]
}
