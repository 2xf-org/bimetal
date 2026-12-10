// Renders scene.html and score.mjs to bimetal.mp4 and poster.png, or serves the scene to watch.
//
//   node render.mjs <path to the 2xf.design checkout> [--serve]
//
// The film takes its tokens, typeface, and mark from the design system, and Playwright from that
// checkout's node_modules. Its piano comes from the sound library of GarageBand or Logic on this
// Mac (see score.mjs). Encoding needs ffmpeg on the PATH.

import { spawn } from "node:child_process";
import { createReadStream, existsSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, extname, join, normalize, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { LENGTH } from "./cues.mjs";
import { score, wave } from "./score.mjs";

const FPS = 60;
const SIZE = { width: 1920, height: 1080 };
const TYPES = {
  ".css": "text/css",
  ".html": "text/html",
  ".mjs": "text/javascript",
  ".ts": "text/plain",
  ".woff2": "font/woff2",
};

const here = dirname(fileURLToPath(import.meta.url));
const [given, mode] = process.argv.slice(2);
if (!given || !existsSync(join(given, "src/styles/index.css"))) {
  console.error("usage: node render.mjs <path to the 2xf.design checkout> [--serve]");
  process.exit(2);
}
const design = resolve(given);

// Serves this folder at / and the design system at /design/, to this machine only.
const server = createServer((request, response) => {
  const path = normalize(decodeURIComponent(new URL(request.url, "http://localhost").pathname));
  const file = path.startsWith("/design/")
    ? join(design, path.slice("/design/".length))
    : join(here, path === "/" ? "scene.html" : path);
  const inside = file.startsWith(design) || file.startsWith(here);
  if (!inside || !existsSync(file)) {
    response.writeHead(404).end();
    return;
  }
  response.writeHead(200, { "content-type": TYPES[extname(file)] ?? "application/octet-stream" });
  createReadStream(file).pipe(response);
});
await new Promise((listening) => server.listen(0, "127.0.0.1", listening));
const address = `http://127.0.0.1:${server.address().port}/?design=/design`;

if (mode === "--serve") {
  console.log(`watch it, without sound, at ${address}`);
} else {
  const { chromium } = createRequire(join(design, "package.json"))("playwright");
  const browser = await chromium.launch();
  const tab = await browser.newPage({ viewport: SIZE, deviceScaleFactor: 1 });
  const status = await film(tab);
  await browser.close();
  server.close();
  if (status !== 0) process.exit(status);
}

async function film(tab) {
  const scratch = await mkdtemp(join(tmpdir(), "bimetal-film-"));
  const sound = join(scratch, "score.wav");
  await writeFile(sound, wave(score()));
  await tab.goto(`${address}&capture`);
  await tab.waitForSelector("html[data-ready]");

  const encoder = spawn(
    "ffmpeg",
    [
      ["-loglevel", "error", "-y"],
      ["-f", "image2pipe", "-framerate", String(FPS), "-i", "-", "-i", sound],
      ["-vf", "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p"],
      ["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"],
      ["-c:v", "libx264", "-preset", "slow", "-crf", "17"],
      ["-c:a", "aac", "-b:a", "192k", "-shortest"],
      ["-movflags", "+faststart", join(here, "bimetal.mp4")],
    ].flat(),
    { stdio: ["pipe", "inherit", "inherit"] },
  );
  const encoded = new Promise((done) => encoder.on("close", done));
  const frames = Math.round(LENGTH * FPS);
  for (let frame = 0; frame < frames; frame++) {
    await tab.evaluate((seconds) => window.film.seek(seconds), frame / FPS);
    const image = await tab.screenshot({ type: "png" });
    if (!encoder.stdin.write(image)) await new Promise((drained) => encoder.stdin.once("drain", drained));
    if (frame % 600 === 0) console.log(`frame ${frame} of ${frames}`);
  }
  encoder.stdin.end();
  const status = await encoded;

  // The poster is the title card, as the film opens.
  await tab.evaluate(() => window.film.seek(0));
  await tab.screenshot({ path: join(here, "poster.png"), type: "png" });
  await rm(scratch, { recursive: true });
  if (status === 0) console.log(`wrote bimetal.mp4 (${LENGTH} s at ${FPS} frames a second) and poster.png`);
  return status;
}
