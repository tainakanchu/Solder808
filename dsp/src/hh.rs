//! Hi-hat: six Schmitt-trigger square oscillators (behavioral, frequency set by
//! their R and C parts) summed into a multiple-feedback band-pass op-amp
//! filter, a VCA fed by closed / open envelope peak detectors, and a final RC
//! high-pass. A closed trigger chokes the open envelope like the original.
//!
//! The six oscillators are the 808's shared "metal" source: the cymbal filters
//! the same bank. They live in [`MetalBank`], owned by the engine, which
//! publishes their sum on [`Bus::metal`]; their R and C parts stay in this
//! voice's part table (indices 0..12), so tolerance, aging and manual part
//! edits retune the bank for both voices at once.

use crate::blocks::{mfb_bandpass, peak_env, vca_gain, PartMap, Square};
use crate::circuit::{Circuit, CircuitBuilder, ElemId, Node, GND};
use crate::parts::{Part, PartKind as K, Unit};
use crate::voice::{audio_taper, Bus, Pulse, Sleeper, Voice};

const VOICE_ID: u32 = 2;
/// Nominal oscillator frequencies of the 808 metallic source.
const OSC_HZ: [f64; 6] = [205.3, 304.4, 369.6, 522.7, 540.0, 800.0];
const OSC_C: f64 = 22e-9;
/// Period of the Schmitt oscillator ≈ K * R * C.
const OSC_K: f64 = 1.4;
const VR_DECAY_MAX: f64 = 600e3;

/// The six square oscillators shared by the hi-hat and the cymbal.
///
/// Why one bank owned by the engine rather than a copy per voice: on the 808
/// both voices tap the same oscillators, so a hi-hat and a cymbal struck
/// together beat against identical frequencies and phases. A second bank
/// computed from the same formula would need its own parts (different
/// tolerance draws, so slightly different pitches) and its own phases, and
/// the pair would no longer sound like one piece of metal. The bank only runs
/// while either voice is awake; its phases simply hold while both sleep, which
/// is inaudible because a free-running bank has arbitrary phase anyway.
pub struct MetalBank {
    osc: [Square; 6],
}

impl Default for MetalBank {
    fn default() -> Self {
        let ph = [0.0, 0.31, 0.57, 0.11, 0.83, 0.42];
        Self {
            osc: ph.map(|phase| Square { phase, inc: 0.0 }),
        }
    }
}

impl MetalBank {
    /// Retune from the hi-hat's part table (R1, C1, … R6, C6 at indices 0..12).
    pub fn tune(&mut self, hh_parts: &[Part], sr: f64) {
        for (i, o) in self.osc.iter_mut().enumerate() {
            let r = hh_parts[2 * i].effective;
            let c = hh_parts[2 * i + 1].effective;
            o.inc = 1.0 / (OSC_K * r * c * sr);
        }
    }

    /// Sum of the six ±1 squares.
    pub fn tick(&mut self) -> f64 {
        self.osc.iter_mut().map(|o| o.tick()).sum()
    }

    /// Current frequencies (Hz) at sample rate `sr`.
    pub fn hz(&self, sr: f64) -> [f64; 6] {
        self.osc.map(|o| o.inc * sr)
    }
}

pub struct HiHat {
    /// Band-pass on the metal source, joined to the rest only through the
    /// behavioral VCA. Left as it is while asleep.
    f: Circuit,
    /// Envelopes.
    a: Circuit,
    /// Output high-pass after the VCA.
    b: Circuit,
    pm: PartMap,
    pulse_ch: Pulse,
    pulse_oh: Pulse,
    sleep: Sleeper,
    sr: f64,
    metal: ElemId,
    trig_ch: ElemId,
    trig_oh: ElemId,
    choke: ElemId,
    choke_left: u32,
    vca_in: ElemId,
    r_decay: ElemId,
    vr_decay: usize,
    bp: Node,
    env_ch: Node,
    env_oh: Node,
    out: Node,
    knob_decay: f64,
}

impl HiHat {
    pub fn new(sr: f64) -> Self {
        let mut pm = PartMap::default();
        const R_NAMES: [&str; 6] = [
            "R1 osc1", "R2 osc2", "R3 osc3", "R4 osc4", "R5 osc5", "R6 osc6",
        ];
        const C_NAMES: [&str; 6] = [
            "C1 osc1", "C2 osc2", "C3 osc3", "C4 osc4", "C5 osc5", "C6 osc6",
        ];
        for (i, f) in OSC_HZ.iter().enumerate() {
            pm.add(R_NAMES[i], K::Carbon, 1.0 / (OSC_K * f * OSC_C));
            pm.add(C_NAMES[i], K::FilmCap, OSC_C);
        }

        // Circuit F: band-pass on the metallic sum.
        let mut fb = CircuitBuilder::new();
        let n_metal = fb.node();
        let metal = fb.vsource(n_metal, GND);
        let bp = mfb_bandpass(
            &mut fb,
            &mut pm,
            n_metal,
            ["R7 BPF in", "C7 BPF", "C8 BPF", "R8 BPF fb"],
            5.6e3,
            1e-9,
            91e3,
        );

        // Circuit A: envelopes.
        pm.target = 1;
        let mut cb = CircuitBuilder::new();
        let (trig_ch, env_ch) = peak_env(
            &mut cb,
            &mut pm,
            ["R9 CH charge", "D1 CH env", "C9 CH env", "R10 CH decay"],
            1e-6,
            33e3,
        );
        let n_t = cb.node();
        let n_c = cb.node();
        let env_oh = cb.node();
        let trig_oh = cb.vsource(n_t, GND);
        pm.r(&mut cb, n_t, n_c, "R11 OH charge", 1e3);
        pm.d(&mut cb, n_c, env_oh, "D2 OH env");
        pm.c(&mut cb, env_oh, GND, "C10 OH env", K::Electrolytic, 1e-6);
        let r_decay = cb.resistor(env_oh, GND, 1.0);
        pm.add("R12 OH decay (fixed)", K::Carbon, 82e3);
        let vr_decay = pm.add("VR1 OH decay", K::Pot, VR_DECAY_MAX);
        let choke = cb.resistor(env_oh, GND, 1e9);

        // Circuit B: output high-pass after the VCA.
        pm.target = 2;
        let mut cb2 = CircuitBuilder::new();
        let n_v = cb2.node();
        let n_out = cb2.node();
        let vca_in = cb2.vsource(n_v, GND);
        pm.c(&mut cb2, n_v, n_out, "C11 HPF", K::FilmCap, 10e-9);
        pm.r(&mut cb2, n_out, GND, "R13 HPF", 2.2e3);

        let (a, b) = (cb.build(sr), cb2.build(sr));
        let sleep = Sleeper::new(sr, &[&a, &b]);
        let mut hh = Self {
            f: fb.build(sr),
            a,
            b,
            pm,
            pulse_ch: Pulse::new(sr),
            pulse_oh: Pulse::new(sr),
            sleep,
            sr,
            metal,
            trig_ch,
            trig_oh,
            choke,
            choke_left: 0,
            vca_in,
            r_decay,
            vr_decay,
            bp,
            env_ch,
            env_oh,
            out: n_out,
            knob_decay: 0.4,
        };
        hh.refresh(&Unit::default());
        hh
    }
}

impl Voice for HiHat {
    fn parts(&self) -> &[Part] {
        &self.pm.parts
    }
    fn parts_mut(&mut self) -> &mut [Part] {
        &mut self.pm.parts
    }

    fn set_knob(&mut self, id: u32, v: f64) {
        if id == 1 {
            self.knob_decay = v;
        }
    }

    fn refresh(&mut self, unit: &Unit) {
        self.pm.parts[self.vr_decay].nominal = VR_DECAY_MAX * audio_taper(self.knob_decay);
        self.sleep.restore(&mut [&mut self.a, &mut self.b]);
        self.pm
            .refresh_all(&mut [&mut self.f, &mut self.a, &mut self.b], unit, VOICE_ID);
        let rd = self.pm.eff(self.vr_decay - 1) + self.pm.eff(self.vr_decay);
        self.a.set_resistance(self.r_decay, rd);
        self.sleep.resume(&[&self.a, &self.b]);
    }

    fn trigger(&mut self, accent: f64, variant: u32) {
        #[cfg(test)]
        if crate::voice::testing::restart_sources() {
            self.f.rest();
        }
        if variant == 0 {
            self.pulse_ch.fire(accent);
            self.choke_left = (self.sr * 3e-3) as u32;
            self.a.set_resistance(self.choke, 100.0);
        } else {
            self.pulse_oh.fire(accent);
        }
        self.sleep.wake(&mut [&mut self.a, &mut self.b]);
    }

    fn tick(&mut self, bus: &Bus) -> f64 {
        if !self.sleep.awake() {
            return 0.0;
        }
        if self.choke_left > 0 {
            self.choke_left -= 1;
            if self.choke_left == 0 {
                self.a.set_resistance(self.choke, 1e9);
            }
        }
        let ch = self.pulse_ch.next(bus);
        let oh = self.pulse_oh.next(bus);
        self.f.rail = bus.rail;
        self.a.rail = bus.rail;
        self.b.rail = bus.rail;
        self.f.set_voltage(self.metal, bus.metal * 0.5);
        self.f.step();
        self.a.set_voltage(self.trig_ch, ch);
        self.a.set_voltage(self.trig_oh, oh);
        self.a.step();
        let gain = vca_gain(self.a.v(self.env_ch)) * 4.0 + vca_gain(self.a.v(self.env_oh)) * 4.0;
        self.b.set_voltage(self.vca_in, self.f.v(self.bp) * gain);
        self.b.step();
        self.sleep.hear(self.b.v(self.out))
    }

    fn active(&self) -> bool {
        self.sleep.awake()
    }

    fn housekeep(&mut self) {
        // Past the pulses the envelopes only fall, so the output only fades.
        let idle = !self.pulse_ch.busy() && !self.pulse_oh.busy();
        self.sleep.housekeep(&[&self.a, &self.b], idle);
    }

    fn set_quiet(&mut self, volts: f64) {
        self.sleep.set_threshold(volts);
    }

    fn accent_draw(&self) -> f64 {
        self.pulse_ch.draw() + self.pulse_oh.draw()
    }
    fn supply_current(&self) -> f64 {
        crate::voice::supply_draw(self.sleep.awake(), &[&self.a, &self.b])
    }
}
