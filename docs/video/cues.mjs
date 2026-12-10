// When things happen in the film, in seconds. The picture and the soundtrack both read these,
// so a sound lands on the frame of the motion it marks.
//
// The film runs at 92 beats a minute. After a five-beat title come seven scenes of eight beats,
// then the end card. A scene changes on the first beat of a bar, where the harmony changes too.

export const BEAT = 60 / 92;

const scene = (number, beat = 0) => (5 + 8 * number + beat) * BEAT;

export const LENGTH = scene(7, 6);

// The design system's in-out curve, as the four numbers of its cubic-bezier.
export const IN_OUT = [0.65, 0, 0.35, 1];

// The lines of the Rust the film shows.
export const LINES = 13;

export const at = {
  // The title shrinks into the corner over one beat.
  move: 4 * BEAT,
  scenes: Array.from({ length: 8 }, (_, number) => scene(number)),
  // Each scene's caption leaves half a beat before the next.
  leave: Array.from({ length: 7 }, (_, number) => scene(number, 7.5)),

  // 0. The Rust, a line every quarter beat.
  code: scene(0, 0.5),
  lines: Array.from({ length: LINES }, (_, line) => scene(0, 1 + line / 4)),

  // 1. The two marks.
  markError: scene(1, 1),
  markExport: scene(1, 2),

  // 2. Bimetal compiles the crate and reads its contract, a row every half beat.
  compile: scene(2, 1),
  contract: scene(2, 2),
  rows: Array.from({ length: 6 }, (_, row) => scene(2, 2.5 + row / 2)),

  // 3. The contract becomes a package for each host.
  fan: scene(3, 1),
  hosts: [scene(3, 2), scene(3, 2.5), scene(3, 3)],

  // 4. Three calls into the Rust: one returns, and two raise the same error.
  calls: [
    { send: scene(4, 0.5), land: scene(4, 1), answered: scene(4, 1.5) },
    { send: scene(4, 3.5), land: scene(4, 4), answered: scene(4, 4.5) },
    { send: scene(4, 5), land: scene(4, 5.5), answered: scene(4, 6) },
  ],

  // 5. The Rust changes, the check finds the packages out of date, and a build fixes them.
  edit: scene(5, 1),
  check: scene(5, 1.5),
  stale: scene(5, 2),
  build: scene(5, 4),
  matched: scene(5, 5),

  // 6. Three ways a value crosses, one every beat.
  ways: [scene(6, 1), scene(6, 2), scene(6, 3)],

  end: scene(7),
};
