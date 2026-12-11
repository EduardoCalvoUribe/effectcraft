//! Import MIDI: a Standard MIDI File becomes sliders and markers on a null layer. The files are
//! generated here from our own events.

use std::path::PathBuf;

use effectcraft_keyframe::Value as KV;
use effectcraft_project::LayerId;
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};
use serde_json::json;

use crate::Session;
use crate::commands::{note_name_for_tests, parse_midi_for_tests};

fn tmp(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!("ec-midi-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

/// One event at an absolute tick of a track.
enum Ev {
    On(u32, u8, u8),
    Off(u32, u8),
    Tempo(u32, u32),
}

fn track(name: &'static str, mut evs: Vec<Ev>) -> Vec<TrackEvent<'static>> {
    let at = |e: &Ev| match *e {
        Ev::On(t, ..) | Ev::Off(t, _) | Ev::Tempo(t, _) => t,
    };
    evs.sort_by_key(at);
    let mut out = vec![TrackEvent { delta: 0.into(), kind: TrackEventKind::Meta(MetaMessage::TrackName(name.as_bytes())) }];
    let mut now = 0;
    for e in &evs {
        let kind = match *e {
            Ev::On(_, k, v) => TrackEventKind::Midi { channel: 0.into(), message: MidiMessage::NoteOn { key: k.into(), vel: v.into() } },
            Ev::Off(_, k) => TrackEventKind::Midi { channel: 0.into(), message: MidiMessage::NoteOff { key: k.into(), vel: 0.into() } },
            Ev::Tempo(_, us) => TrackEventKind::Meta(MetaMessage::Tempo(us.into())),
        };
        out.push(TrackEvent { delta: (at(e) - now).into(), kind });
        now = at(e);
    }
    out.push(TrackEvent { delta: 0.into(), kind: TrackEventKind::Meta(MetaMessage::EndOfTrack) });
    out
}

/// A format-1 file at 480 ticks per beat (120 bpm unless a tempo event says otherwise).
fn midi(tracks: Vec<Vec<TrackEvent<'static>>>) -> Vec<u8> {
    let smf = Smf { header: Header::new(Format::Parallel, Timing::Metrical(480.into())), tracks };
    let mut bytes = vec![];
    smf.write_std(&mut bytes).unwrap();
    bytes
}

fn session() -> Session {
    let mut s = Session::default();
    s.execute("comp.new", json!({"name": "Main", "width": 64, "height": 48, "duration": 10, "frameRate": 10})).unwrap();
    s
}

fn import(s: &mut Session, bytes: &[u8], extra: serde_json::Value) -> crate::Result<serde_json::Value> {
    let path = tmp("song.mid");
    std::fs::write(&path, bytes).unwrap();
    let mut p = json!({"path": path.to_string_lossy()});
    p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    s.execute("keys.midiImport", p)
}

fn slider(s: &Session, layer: u64, name: &str) -> Vec<(f64, f64)> {
    let l = s.active_comp().unwrap().layer(LayerId(layer)).unwrap();
    let g = l.props.sub("effects").unwrap().groups().find(|g| g.name == name).unwrap_or_else(|| panic!("no slider {name}"));
    g.get("slider").unwrap().keys.iter().map(|k| (k.time.seconds(), k.value.as_f64())).collect()
}

/// The value a stepped slider shows at `t`.
fn at(keys: &[(f64, f64)], t: f64) -> f64 {
    keys.iter().rev().find(|k| k.0 <= t + 1e-9).map_or(0.0, |k| k.1)
}

#[test]
fn note_times_follow_the_tempo_map() {
    // Beat 1 at 120 bpm lasts 0.5 s; the tempo then halves, so beat 2 lasts 1 s.
    let bytes = midi(vec![track("Lead", vec![Ev::Tempo(480, 1_000_000), Ev::On(0, 60, 100), Ev::Off(480, 60), Ev::On(480, 62, 100), Ev::Off(960, 62)])]);
    let tracks = parse_midi_for_tests(&bytes).unwrap();
    let n = &tracks[0].notes;
    assert!((n[0].end - 0.5).abs() < 1e-9, "first beat: {}", n[0].end);
    assert!((n[1].start - 0.5).abs() < 1e-9 && (n[1].end - 1.5).abs() < 1e-9, "second beat is twice as long: {n:?}");
    assert_eq!(note_name_for_tests(60, 0), "C4");
}

#[test]
fn a_note_on_with_velocity_zero_ends_the_note_and_a_loose_note_ends_with_its_track() {
    let bytes = midi(vec![track("T", vec![Ev::On(0, 60, 90), Ev::On(480, 60, 0), Ev::On(480, 64, 90), Ev::Off(960, 62)])]);
    let n = &parse_midi_for_tests(&bytes).unwrap()[0].notes;
    assert!((n[0].end - 0.5).abs() < 1e-9, "velocity 0 is a note-off");
    assert!(n[1].end > n[1].start, "the unclosed note still has a length");
}

#[test]
fn import_makes_sliders_that_follow_timing_velocity_and_pitch() {
    let mut s = session();
    let before = s.history.undo.len();
    // A quiet note then a loud higher one, a gap between, and a second track.
    let bytes = midi(vec![
        track("Lead", vec![Ev::On(0, 60, 40), Ev::Off(480, 60), Ev::On(960, 72, 120), Ev::Off(1440, 72)]),
        track("Drums", vec![Ev::On(0, 36, 100), Ev::Off(120, 36), Ev::On(480, 38, 100), Ev::Off(600, 38)]),
    ]);
    let r = import(&mut s, &bytes, json!({})).unwrap();
    assert_eq!(s.history.undo.len(), before + 1, "one undo step");
    assert_eq!(r["notes"], 4);
    let layer = r["layer"].as_u64().unwrap();

    let gate = slider(&s, layer, "Lead Gate");
    assert!(at(&gate, 0.25) > 0.0 && at(&gate, 0.75) == 0.0 && at(&gate, 1.25) > 0.0, "gate follows the notes: {gate:?}");

    let vel = slider(&s, layer, "Lead Velocity");
    assert!(at(&vel, 1.25) > at(&vel, 0.25), "the louder note reads higher: {vel:?}");

    let pitch = slider(&s, layer, "Lead Pitch");
    assert_eq!(at(&pitch, 0.25), 60.0);
    assert_eq!(at(&pitch, 0.75), 60.0, "pitch holds after release");
    assert_eq!(at(&pitch, 1.25), 72.0);

    // Each distinct drum pitch has its own lane, so one drum can drive one effect.
    let kick = slider(&s, layer, "Drums C3 (36)");
    let snare = slider(&s, layer, "Drums D3 (38)");
    assert!(at(&kick, 0.05) > 0.0 && at(&kick, 0.55) == 0.0, "kick: {kick:?}");
    assert!(at(&snare, 0.55) > 0.0 && at(&snare, 0.05) == 0.0, "snare: {snare:?}");

    // The hit pulse peaks at the note and has fallen away before the next one.
    let hit = slider(&s, layer, "Lead Hit");
    assert!(hit[0].1 > 0.0 && hit[1].1 == 0.0 && hit[1].0 < 1.0, "hit falls to 0 before the next note: {hit:?}");

    let l = s.active_comp().unwrap().layer(LayerId(layer)).unwrap();
    assert_eq!(l.markers.len(), 4, "a marker at every note start");
    assert!(l.props.sub("effects").unwrap().groups().all(|g| g.get("slider").unwrap().keys.iter().all(|k| matches!(k.value, KV::Scalar(_)))));

    s.execute("edit.undo", json!({})).unwrap();
    assert!(s.active_comp().unwrap().layers.is_empty());
}

#[test]
fn import_options_and_refusals() {
    let mut s = session();
    let bytes = midi(vec![track("T", vec![Ev::On(0, 60, 100), Ev::Off(480, 60)])]);
    let r = import(&mut s, &bytes, json!({"perPitch": false, "markers": false})).unwrap();
    assert_eq!(r["markers"], 0);
    assert_eq!(r["sliders"], 4, "gate, velocity, pitch and hit only");

    let err = import(&mut s, b"not a midi file", json!({})).unwrap_err().to_string();
    assert!(err.contains("MIDI"), "{err}");
    let empty = midi(vec![track("Silent", vec![])]);
    assert!(import(&mut s, &empty, json!({})).unwrap_err().to_string().contains("no notes"));
}
