// The film's soundtrack: one piano, low and dark, in C minor.
//
// The piano is the Steinway that ships in the sound library of GarageBand and Logic, read from
// this Mac as the film renders. Apple licenses that library for soundtracks, and none of its
// recordings are in this repository, so a render needs a Mac with either app's sounds installed.
//
// The left hand keeps a slow figure under middle C, one or two harmonies a scene. The right hand
// plays only when something happens on screen, at the time cues.mjs gives the picture for it:
// each mark, each entry of the contract and each package is a note, a result is a note held,
// and an error is a note let go at once, the same one in every package.

import { closeSync, openSync, readSync } from "node:fs";

import { BEAT, LENGTH, at } from "./cues.mjs";

const RATE = 48_000;
const SAMPLES = Math.ceil(LENGTH * RATE);

// The library's quietest layer of the piano: 16-bit stereo at 44.1 kHz, one long file, with a
// key recorded every three semitones. Each pair is the key and the frame its recording starts at.
const LIBRARY = "/Library/Application Support/Logic/EXS Factory Samples/01 Acoustic Pianos";
const PIANO = `${LIBRARY}/Steinway Piano_consolidated.caf`;
const RECORDED_RATE = 44_100;
const AUDIO_STARTS = 4096;
const RECORDED = [
  [21, 0], [24, 803840], [27, 1923072], [30, 3144704], [33, 4078592], [36, 5128192],
  [39, 5952512], [42, 6885376], [46, 7634944], [48, 8565760], [51, 9375744], [54, 9987072],
  [57, 10770432], [60, 11357184], [63, 11707392], [66, 12300288], [69, 12679168], [72, 13153280],
  [75, 13572096], [78, 13813760], [81, 14001152], [84, 14314496], [87, 14452736], [90, 14559232],
]; // prettier-ignore
const LONGEST = 14 * RECORDED_RATE;

const channels = () => [new Float32Array(SAMPLES), new Float32Array(SAMPLES)];

// What is heard as played, and what is sent to the room.
const dry = channels();
const wet = channels();
const SEND = 0.22;

// The recording of each key, read once.
const recordings = new Map();
function recording(file, index) {
  if (!recordings.has(index)) {
    const [, first] = RECORDED[index];
    const next = RECORDED[index + 1]?.[1] ?? first + 3 * RECORDED_RATE;
    const frames = Math.min(LONGEST, next - first);
    const bytes = Buffer.alloc(frames * 4);
    readSync(file, bytes, 0, bytes.length, AUDIO_STARTS + first * 4);
    const sides = [new Float32Array(frames), new Float32Array(frames)];
    for (let frame = 0; frame < frames; frame++) {
      sides[0][frame] = bytes.readInt16BE(frame * 4) / 32_768;
      sides[1][frame] = bytes.readInt16BE(frame * 4 + 2) / 32_768;
    }
    recordings.set(index, sides);
  }
  return recordings.get(index);
}

// One key, struck at `time` and damped at `until`. It plays the recording of the nearest
// recorded key, a little faster or slower to reach the pitch.
function key(file, { time, pitch, level, until }) {
  let nearest = 0;
  for (const [index, [recorded]] of RECORDED.entries()) {
    if (Math.abs(recorded - pitch) < Math.abs(RECORDED[nearest][0] - pitch)) nearest = index;
  }
  const sides = recording(file, nearest);
  const frames = sides[0].length;
  const step = (2 ** ((pitch - RECORDED[nearest][0]) / 12) * RECORDED_RATE) / RATE;
  const start = Math.round(time * RATE);
  const lifted = Math.round(until * RATE) - start;
  const count = Math.min(lifted + Math.round(0.6 * RATE), Math.floor((frames - 2) / step), SAMPLES - start);
  for (let index = 0; index < count; index++) {
    const spot = index * step;
    const frame = Math.floor(spot);
    const part = spot - frame;
    const damper = index < lifted ? 1 : Math.exp(-(index - lifted) / (0.09 * RATE));
    // The end of a recording fades, so a note cut short by the next recording does not click.
    const gain = level * damper * Math.min(1, (count - index) / 2400);
    const heard = sides.map((side) => (side[frame] * (1 - part) + side[frame + 1] * part) * gain);
    // The recording puts the low strings well to the left, so each side takes some of the other.
    for (const side of [0, 1]) {
      const sample = heard[side] * 0.72 + heard[1 - side] * 0.28;
      dry[side][start + index] += sample;
      wet[side][start + index] += sample * SEND;
    }
  }
}

// The same small numbers on every run, so the film renders to the same bytes.
let seed = 0x2f2f;
function random() {
  seed = (seed + 0x6d2b79f5) | 0;
  let mixed = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
  return ((mixed ^ (mixed >>> 14)) >>> 0) / 2 ** 31 - 1;
}

// The bars of the film: the pedal lifts at the start of each.
const BARS = [0, at.scenes[0]];
for (let bar = 1; at.scenes[0] + bar * 4 * BEAT < LENGTH; bar++) BARS.push(at.scenes[0] + bar * 4 * BEAT);
BARS.push(LENGTH);
// When the pedal lifts for a note played at `time`. A note in the last half beat of a bar is
// held through the next.
const lift = (time) => BARS.find((bar) => bar - time > BEAT / 2);

// The harmony of each bar: a bass note and the four notes of the figure above it. The film
// goes from C minor to A flat, lifts to E flat for the contract, and comes home through G.
const C_MINOR = { bass: 36, notes: [43, 48, 51, 55] };
const A_FLAT = { bass: 32, notes: [44, 48, 51, 56] };
const E_FLAT = { bass: 39, notes: [46, 51, 55, 58] };
const F_MINOR = { bass: 29, notes: [41, 48, 53, 56] };
const G_SEVENTH = { bass: 31, notes: [43, 50, 53, 59] };
const HARMONY = [
  [C_MINOR, C_MINOR],
  [A_FLAT, A_FLAT],
  [E_FLAT, E_FLAT],
  [F_MINOR, G_SEVENTH],
  [C_MINOR, A_FLAT],
  [F_MINOR, F_MINOR],
  [G_SEVENTH, G_SEVENTH],
];
// The figure of a bar: which of the four notes sounds on which eighth. It climbs the chord over
// the first half of the bar and comes back down over the second, without a rest.
const FIGURE = [
  [0, 0],
  [1, 1],
  [2, 2],
  [3, 3],
  [5, 2],
  [6, 1],
  [7, 2],
];

// The left hand.
function accompaniment(piano) {
  for (const [scene, bars] of HARMONY.entries()) {
    for (const [bar, { bass, notes }] of bars.entries()) {
      const start = at.scenes[scene] + bar * 4 * BEAT;
      const until = start + 4 * BEAT;
      // The bass on the first beat, and its fifth on the third.
      piano({ time: start, pitch: bass, level: 0.2, until });
      piano({ time: start + 2 * BEAT, pitch: bass + 7, level: 0.1, until });
      for (const [eighth, which] of FIGURE) {
        // No two notes are quite as loud or quite on time, and the top of the climb leans.
        const level = (eighth === 3 ? 0.12 : 0.085) * (1 + random() * 0.15);
        const time = start + (eighth * BEAT) / 2 + (eighth === 0 ? 0 : random() * 0.008);
        piano({ time, pitch: notes[which], level, until });
      }
    }
  }
}

// The right hand, and what it plays when something happens on screen.
function melody(piano) {
  // A note, or a chord rolled from the bottom, held until the pedal lifts.
  const play = (time, pitches, level = 0.24, until = lift(time)) => {
    for (const [index, pitch] of [pitches].flat().entries()) {
      piano({ time: time + index * 0.045, pitch, level, until });
    }
  };
  // A note let go at once.
  const short = (time, pitch, level) => piano({ time, pitch, level, until: time + 0.1 });

  // The title: a low C, then the chord broken upward to the first scene.
  play(0.1, [24, 36], 0.2);
  for (const [index, pitch] of [48, 51, 55, 60, 62, 63].entries()) {
    play(0.1 + BEAT + (index * BEAT) / 2, pitch, 0.12 + index * 0.008);
  }
  // The Rust as it arrives.
  play(at.code, [48, 55], 0.12);

  // The two marks.
  play(at.markError, 63, 0.18);
  play(at.markExport, 67, 0.2);

  // The crate compiles up the chord, and each entry of the contract is a note of the scale.
  for (const [index, pitch] of [58, 63, 67].entries()) play(at.compile + (index * BEAT) / 4, pitch, 0.13);
  for (const [row, pitch] of [60, 62, 63, 65, 67, 70].entries()) play(at.rows[row], pitch, 0.15);

  // A note for each package.
  for (const [host, pitch] of [65, 68, 72].entries()) play(at.hosts[host], pitch, 0.17);

  // A result is held, and the error is one note let go at once, the same in both packages.
  const [result, refused] = [72, 63];
  const [first, second, third] = at.calls;
  play(first.answered, result, 0.2);
  short(second.answered, refused, 0.2);
  short(third.answered, refused, 0.2);

  // The edit, the check that refuses it, and the build that answers.
  play(at.edit, 68, 0.15);
  short(at.stale, 61, 0.18);
  for (const [index, pitch] of [60, 65, 68, 72].entries()) play(at.build + (index * BEAT) / 4, pitch, 0.13);
  play(at.matched, [53, 60, 65], 0.18);

  // A note for each way a value crosses, climbing to the end card's chord.
  for (const [way, pitch] of [67, 71, 74].entries()) play(at.ways[way], pitch, 0.18);
  // The end card's chord adds the ninth, and rolls slower than the others.
  for (const [index, pitch] of [24, 36, 43, 50, 51, 55, 62, 67].entries()) {
    piano({ time: at.end + index * 0.09, pitch, level: 0.2, until: LENGTH });
  }
}

// A warm room: eight damped echoes side by side, then four that smear them.
function room(input, spread) {
  const scaled = (size) => Math.round(((size + spread) * RATE) / 44_100);
  const sound = new Float32Array(SAMPLES);
  for (const size of [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617].map(scaled)) {
    const line = new Float32Array(size);
    let [spot, damped] = [0, 0];
    for (let index = 0; index < SAMPLES; index++) {
      const back = line[spot];
      damped = back * 0.65 + damped * 0.35;
      line[spot] = input[index] * 0.015 + damped * 0.85;
      spot = (spot + 1) % size;
      sound[index] += back;
    }
  }
  for (const size of [556, 441, 341, 225].map(scaled)) {
    const line = new Float32Array(size);
    let spot = 0;
    for (let index = 0; index < SAMPLES; index++) {
      const back = line[spot];
      line[spot] = sound[index] + back * 0.5;
      spot = (spot + 1) % size;
      sound[index] = back - sound[index];
    }
  }
  return sound;
}

/** The whole soundtrack, as left and right samples between -1 and 1. */
export function score() {
  const file = openSync(PIANO, "r");
  const piano = (note) => key(file, note);
  accompaniment(piano);
  melody(piano);
  closeSync(file);
  const rooms = [room(wet[0], 0), room(wet[1], 23)];
  const mixed = channels();
  let peak = 0;
  for (let index = 0; index < SAMPLES; index++) {
    const left = (LENGTH - index / RATE) / (3 * BEAT);
    const fade = Math.min(1, Math.max(0, left)) ** 2;
    for (const side of [0, 1]) {
      // A soft ceiling, so a full chord rounds off and does not clip.
      const sample = Math.tanh((dry[side][index] + rooms[side][index] * 3) * 1.5) * fade;
      mixed[side][index] = sample;
      peak = Math.max(peak, Math.abs(sample));
    }
  }
  for (const side of mixed) for (let index = 0; index < SAMPLES; index++) side[index] *= 0.89 / peak;
  return mixed;
}

/** `sound` as a 16-bit stereo WAV file. */
export function wave([left, right]) {
  const bytes = Buffer.alloc(44 + SAMPLES * 4);
  bytes.write("RIFF", 0);
  bytes.writeUInt32LE(36 + SAMPLES * 4, 4);
  bytes.write("WAVEfmt ", 8);
  bytes.writeUInt32LE(16, 16);
  bytes.writeUInt16LE(1, 20);
  bytes.writeUInt16LE(2, 22);
  bytes.writeUInt32LE(RATE, 24);
  bytes.writeUInt32LE(RATE * 4, 28);
  bytes.writeUInt16LE(4, 32);
  bytes.writeUInt16LE(16, 34);
  bytes.write("data", 36);
  bytes.writeUInt32LE(SAMPLES * 4, 40);
  for (let index = 0; index < SAMPLES; index++) {
    bytes.writeInt16LE(Math.round(left[index] * 32_767), 44 + index * 4);
    bytes.writeInt16LE(Math.round(right[index] * 32_767), 46 + index * 4);
  }
  return bytes;
}
