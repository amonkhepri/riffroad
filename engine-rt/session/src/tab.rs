//! Play a single arrangement on the virtual guitar. The chart clock is the audio clock,
//! including rests. Render off the audio thread, either a short preview or a normal backing.

use std::sync::OnceLock;

use opensmith_audio::Track;
use opensmith_dsp::fx::biquad::Biquad;
use opensmith_dsp::fx::resample::resample_fast;
use opensmith_dsp::guitar::{render_with, Excitation, GuitarSound, Kind, Samples, Voice};
use opensmith_dsp::Tuning;
use opensmith_game::chart::Techniques;
use opensmith_game::Chart;

use crate::samples::SampleBank;
use crate::studio::SAMPLE_RATE;

const SR: f64 = SAMPLE_RATE as f64;
// Bound allocations even for an imported chart with a bogus duration and no audio file.
const MAX_FRAMES: f64 = 30.0 * 60.0 * SR;

/// The original part, without the easier substitutes the game may show the player.
fn voices(chart: &Chart) -> Vec<Voice> {
    let top = chart.arrangement.max_difficulty;
    let tuning = &chart.arrangement.tuning;
    let mut out = Vec::new();
    let mut add = |time: f64, sustain: f64, string: usize, fret: i32, tech: &Option<Techniques>| {
        let t = tech.clone().unwrap_or_default();
        let palm = t.palm_mute == Some(true);
        let length = if sustain > 0.0 {
            sustain
        } else if palm {
            0.1
        } else {
            0.2
        };
        let level = if t.accent == Some(true) { 1.0 } else { 0.8 };
        let open = tuning.strings[string] as f64 + tuning.cents / 100.0;
        let mut midi = open + fret as f64;
        let excitation = if t.mute == Some(true) {
            Excitation::Dead { level }
        } else if t.harmonic == Some(true) {
            midi = open;
            let n = match fret {
                12 => 2,
                7 | 19 => 3,
                5 | 24 => 4,
                4 | 9 | 16 => 5,
                _ => 6,
            };
            Excitation::Harmonic { level, n }
        } else if t.hammer_on == Some(true) || t.pull_off == Some(true) || t.tap == Some(true) {
            Excitation::Legato { level: level * 0.7 }
        } else {
            Excitation::Pick { level, pos: 0.17 }
        };
        let glide = if let Some(to) = t.slide_to {
            vec![(length * 0.8, f64::from(to) - fret as f64)]
        } else if let Some(bend) = t.bend.filter(|b| *b > 0.0) {
            vec![(length.min(0.2), f64::from(bend))]
        } else {
            Vec::new()
        };
        // The bank is in E standard. Fall back to the oscillator for uncovered pitches.
        let kind = if palm { Kind::PalmMute } else { Kind::Plain };
        let recorded =
            (tuning.cents == 0.0 && t.harmonic != Some(true)).then(|| (midi as i32 - Tuning::STANDARD.open_midi[string], kind, 0));
        out.push(Voice {
            string,
            start: time,
            end: time + length,
            midi,
            glide,
            excitation,
            palm,
            recorded,
            vibrato: if t.vibrato == Some(true) { 0.15 } else { 0.0 },
            buzz: 0.0,
        });
    };
    for n in chart.notes.iter().filter(|n| n.levels[1] == top) {
        add(n.time, n.sustain, n.string as usize, i32::from(n.fret), &n.techniques);
    }
    for c in chart.chords.iter().filter(|c| c.levels[1] == top) {
        for (string, &fret) in chart.chord_templates[c.template].frets.iter().enumerate() {
            if fret >= 0 {
                add(c.time, c.sustain, string, fret, &c.techniques);
            }
        }
    }
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut next = [chart.meta.duration; 6];
    for voice in out.iter_mut().rev() {
        voice.end = voice.end.min(next[voice.string]);
        next[voice.string] = voice.start;
    }
    out
}

static GUITAR: OnceLock<Option<SampleBank>> = OnceLock::new();

/// Decode the built-in notes only once. The library can get a head start on the first preview.
pub fn prepare() {
    GUITAR.get_or_init(|| SampleBank::players().ok()?.into_iter().next());
}

fn render(part: &[Voice], seconds: f64) -> Vec<f32> {
    prepare();
    let bank = GUITAR.get().and_then(Option::as_ref);
    let sound = GuitarSound { sample_rate: SR, peak: 0.6, hum: 0.0, hiss: 0.0, ..GuitarSound::default() };
    let mut data = render_with(part, seconds, &sound, 7, bank.map(|b| b as &dyn Samples));
    // A little drive and a cabinet roll-off, independent of the player's live amp.
    let mut cab = Biquad::lowpass(SAMPLE_RATE as f32, 4600.0, 0.707);
    for v in &mut data {
        *v = 0.55 * cab.process((*v * 4.0).tanh());
        if v.abs() < 1e-20 {
            cab.reset();
        }
    }
    data
}

/// Start just before an attack near the usual preview point, even on a sparse solo part.
/// Trim trailing rests so a short passage does not loop through half a minute of silence.
pub fn preview(chart: &Chart, preferred: f64, seconds: f64) -> Option<(Vec<f32>, u32)> {
    let mut part = voices(chart);
    let attack = part.iter().find(|v| v.start >= preferred).or_else(|| part.first())?.start;
    let start = (attack - 0.1).max(0.0);
    let end = (start + seconds).min(chart.meta.duration);
    part.retain(|v| v.start >= start && v.start < end);
    let mut length = 0.0_f64;
    for v in &mut part {
        v.start -= start;
        v.end -= start;
        length = length.max(v.end + 0.35);
    }
    let duration = length.min(end - start).min(seconds);
    (duration > 0.0 && duration * SR <= MAX_FRAMES).then(|| (render(&part, duration), SAMPLE_RATE))
}

/// Render at the bank's rate, then convert once to the device rate. The chart already has
/// the player's tuning. Its recording offset and any further transposition do not apply.
pub fn backing(chart: &Chart, rate: u32) -> Result<Option<Track>, &'static str> {
    let seconds = chart.meta.duration;
    if rate == 0 || seconds * f64::from(rate.max(SAMPLE_RATE)) > MAX_FRAMES {
        return Err("tablature trop longue pour la synthèse");
    }
    let part = voices(chart);
    if part.is_empty() {
        return Ok(None);
    }
    let mut data = render(&part, seconds);
    if rate != SAMPLE_RATE {
        data = resample_fast(&data, SAMPLE_RATE as f32, rate as f32, 16);
        data.resize((seconds * f64::from(rate)).ceil() as usize, 0.0);
    }
    Ok(Some(Track::from_interleaved(&data, 1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensmith_game::chart::{Chord, ChordTemplate, Note};

    #[test]
    fn only_a_repeated_string_is_damped_and_chords_follow_the_tuning() {
        let mut chart = Chart::from_json(include_str!("../../game/tests/fixtures/demo_rock.json")).unwrap();
        chart.arrangement.tuning.strings = Tuning::DROP_D.open_midi.to_vec();
        chart.arrangement.capo = 2;
        chart.hand_shapes.clear();
        chart.chord_templates =
            vec![ChordTemplate { name: "E5".into(), frets: vec![2, 2, 2, -1, -1, -1], fingers: vec![0, 0, 0, -1, -1, -1] }];
        chart.chords = vec![Chord { time: 2.0, template: 0, sustain: 1.0, levels: [2, 4], strum: None, techniques: None }];
        chart.notes = vec![
            Note { time: 2.0, string: 0, fret: 2, sustain: 1.0, levels: [0, 1], techniques: None },
            Note {
                time: 2.5,
                string: 0,
                fret: 4,
                sustain: 0.0,
                levels: [2, 4],
                techniques: Some(Techniques { palm_mute: Some(true), ..Default::default() }),
            },
        ];
        chart.validate().unwrap();
        let part = voices(&chart);
        assert_eq!(part.iter().map(|v| v.midi).collect::<Vec<_>>(), [40.0, 47.0, 52.0, 42.0]);
        assert_eq!(part.iter().map(|v| v.end).collect::<Vec<_>>(), [2.5, 3.0, 3.0, 2.6]);
        assert_eq!(part[3].recorded, Some((2, Kind::PalmMute, 0)));
        chart.arrangement.tuning.cents = -25.0;
        let part = voices(&chart);
        assert_eq!(part[0].midi, 39.75);
        assert!(part[0].recorded.is_none());
    }
}
